//! The commit-end write judge (docs/design/TYPED.md D5, sections 4.3 and
//! 4.5): enforced `unique` tuples and link-count bounds (`card`,
//! `inverse_card`), judged over the final staged state of a commit and only
//! on what the commit moves (D3). Both callers of `stage` (`commit_locked`
//! and `stage_only`) run it after every mutation is staged and before the
//! overlay becomes a batch. Replays are not judged (D6). A refusal names
//! another object only when the acting principal may read it, and gives a
//! link count only when the principal may read every object the counted
//! links end at (D10).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde_json::Value;

use super::Stage;
use crate::graph::{Graph, LinkKey};
use crate::model::Entity;
use crate::policy::{self, Principal};
use crate::schema::{Card, LinkType, ObjectType, PropType, Schema};
use crate::time::parse_ts;
use crate::{Error, Result};

/// What a refusal says instead of the id of an object the acting principal
/// may not read (D10).
const HIDDEN: &str = "another object you cannot read";

/// Judge the commit staged in `st` for `p`: `unique_conflict`, then
/// `card_max` and `card_min`, refusing on the first violation.
pub(super) fn judge_commit(schema: &Schema, st: &Stage<'_>, p: &Principal) -> Result<()> {
    if st.replay {
        return Ok(());
    }
    for ty in schema.object_types.values().filter(|t| !t.unique.is_empty()) {
        judge_unique(schema, st, p, ty)?;
    }
    for lt in schema.link_types.values().filter(|l| l.card.is_some() || l.inverse_card.is_some()) {
        judge_card(schema, st, p, lt)?;
    }
    Ok(())
}

/// `e`'s id when `p` may read it.
fn readable<'a>(p: &Principal, e: &'a Entity, g: &Graph) -> Option<&'a str> {
    policy::visible(p, e, g).then_some(e.id.as_str())
}

/// `e`'s id when `p` may read it, else [`HIDDEN`].
fn shown<'a>(p: &Principal, e: &'a Entity, g: &Graph) -> &'a str {
    readable(p, e, g).unwrap_or(HIDDEN)
}

// ── unique (section 4.3) ─────────────────────────────────────────────────

/// No two objects of `ty` or its subtypes share a tuple of `ty.unique`
/// within a workspace. Judged for each object the commit creates (a stored
/// one it deleted and wrote again included, [`Stage::before`]) or whose
/// tuple it changes, against every other object of the final state: those
/// the commit touches, and the stored ones it neither replaces nor deletes.
/// A tuple with a missing or `null` member is exempt. An empty tuple names
/// nothing to compare and is passed over (compile refuses one; a schema
/// built in code may still hold it).
fn judge_unique(schema: &Schema, st: &Stage<'_>, p: &Principal, ty: &ObjectType) -> Result<()> {
    // Most commits stage no object of the type: they move none of its tuples.
    if !st.ents.values().flatten().any(|e| schema.kind_is(&e.kind, &ty.name)) {
        return Ok(());
    }
    let scope: Vec<String> = schema.concrete_kinds(&ty.name);
    let in_scope: HashSet<&str> = scope.iter().map(String::as_str).collect();
    let staged: Vec<&Entity> = st.ents.values().flatten().filter(|e| in_scope.contains(e.kind.as_str())).collect();
    for members in ty.unique.iter().filter(|m| !m.is_empty()) {
        let tuple = Tuple::new(schema, &scope, members);
        let mut moved: Vec<(&Entity, Vec<Cow<'_, str>>)> = staged
            .iter()
            .filter_map(|e| {
                let key = tuple.key(e)?;
                let before = st.before(&e.id).and_then(|b| tuple.key(b));
                (before.as_ref() != Some(&key)).then_some((*e, key))
            })
            .collect();
        if moved.is_empty() {
            continue;
        }
        moved.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        let wanted: HashSet<(&str, &[Cow<'_, str>])> =
            moved.iter().map(|(e, k)| (e.workspace.as_str(), k.as_slice())).collect();
        // Most objects in scope hold, for some member, a value no moved
        // tuple holds: they are passed over at that member, before the rest
        // of their tuple is read. Members are tried most varied first, so a
        // member every object shares (an index's `source`) filters nothing
        // wherever it stands in the tuple.
        let mut values: Vec<(usize, HashSet<&str>)> = (0..members.len())
            .map(|i| (i, moved.iter().filter_map(|(_, k)| k.get(i)).map(Cow::as_ref).collect()))
            .collect();
        values.sort_by_key(|(i, v)| (std::cmp::Reverse(v.len()), *i));
        let stored = scope.iter().flat_map(|k| st.g.of_kind(k)).filter(|e| !st.ents.contains_key(&e.id));
        let mut holders: HashMap<(&str, Vec<Cow<'_, str>>), Vec<&Entity>> = HashMap::new();
        for e in staged.iter().copied().chain(stored) {
            if !values.iter().all(|(i, v)| tuple.member(e, *i).is_some_and(|m| v.contains(m.as_ref()))) {
                continue;
            }
            let Some(key) = tuple.key(e) else { continue };
            if wanted.contains(&(e.workspace.as_str(), key.as_slice())) {
                holders.entry((e.workspace.as_str(), key)).or_default().push(e);
            }
        }
        for (e, key) in moved {
            let other = holders
                .get(&(e.workspace.as_str(), key))
                .and_then(|hs| hs.iter().filter(|h| h.id != e.id).min_by(|a, b| a.id.cmp(&b.id)));
            if let Some(other) = other {
                return Err(Error::violation(
                    "unique_conflict",
                    format!(
                        "{} and {} share unique ({}) of {}",
                        e.id,
                        shown(p, other, st.g),
                        members.join(", "),
                        ty.name
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// One unique tuple, with which of its members are timestamps in each kind
/// of its scope (a subtype may redeclare a member).
struct Tuple<'a> {
    members: &'a [String],
    timestamps: HashMap<&'a str, Vec<bool>>,
}

impl<'a> Tuple<'a> {
    fn new(schema: &Schema, scope: &'a [String], members: &'a [String]) -> Self {
        let timestamps = scope
            .iter()
            .map(|kind| {
                let ts = members
                    .iter()
                    .map(|m| schema.prop_def(kind, m).is_some_and(|d| d.ty == PropType::Timestamp))
                    .collect();
                (kind.as_str(), ts)
            })
            .collect();
        Self { members, timestamps }
    }

    /// The canonical text of `e`'s values for the members, or `None` when
    /// one is missing or `null` (exempt).
    fn key<'e>(&self, e: &'e Entity) -> Option<Vec<Cow<'e, str>>> {
        (0..self.members.len()).map(|i| self.member(e, i)).collect()
    }

    /// The canonical text of `e`'s value for member `i`, or `None` when it
    /// is missing or `null` (or the tuple has no member `i`).
    fn member<'e>(&self, e: &'e Entity, i: usize) -> Option<Cow<'e, str>> {
        let v = e.props.get(self.members.get(i)?).filter(|v| !v.is_null())?;
        let timestamp = self.timestamps.get(e.kind.as_str()).is_some_and(|t| t.get(i) == Some(&true));
        Some(canonical(v, timestamp))
    }
}

/// A value as unique tuples compare it: its text, case-sensitively; a
/// timestamp as epoch milliseconds, so `2026-01-01` equals its millisecond
/// value (a string that is no date or date-time stays as written). A string
/// is borrowed, not copied.
pub(crate) fn canonical(v: &Value, timestamp: bool) -> Cow<'_, str> {
    if timestamp && let Some(ms) = v.as_str().and_then(parse_ts) {
        return Cow::Owned(ms.to_string());
    }
    match v {
        Value::String(s) => Cow::Borrowed(s),
        other => Cow::Owned(other.to_string()),
    }
}

// ── card and inverse_card (section 4.5) ──────────────────────────────────

/// The links of a type a bound counts, at one object.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    /// Links that start at the object (`card`).
    Source,
    /// Links that end at the object (`inverse_card`).
    Target,
    /// Links the object takes part in at either end (`card` of a symmetric type).
    Either,
}

impl End {
    /// The objects of `key` this end counts the link for.
    fn of(self, key: &LinkKey) -> impl Iterator<Item = &str> {
        self.ends(&key.0, &key.2)
    }

    /// The objects of a link from `from` to `to` this end counts it for.
    pub(crate) fn ends<'k>(self, from: &'k str, to: &'k str) -> impl Iterator<Item = &'k str> {
        let ids = match self {
            End::Source => [Some(from), None],
            End::Target => [Some(to), None],
            End::Either => [Some(from), Some(to)],
        };
        ids.into_iter().flatten()
    }

    /// Stored links of `rel` at `id` in `g` (links the reasoner derives never count).
    fn count(self, g: &Graph, id: &str, rel: &str) -> i64 {
        let n = |edges: &[(String, String)]| edges.iter().filter(|(r, _)| r == rel).count();
        let total = match self {
            End::Source => n(g.out_edges(id)),
            End::Target => n(g.in_edges(id)),
            End::Either => n(g.out_edges(id)) + n(g.in_edges(id)),
        };
        i64::try_from(total).unwrap_or(i64::MAX)
    }

    /// May an object of `kind` take part in `lt` at this end? Only such
    /// objects are held to a minimum. An empty list allows any kind but
    /// cannot carry a minimum (compile refuses one), so it holds none here.
    pub(crate) fn allows(self, schema: &Schema, lt: &LinkType, kind: &str) -> bool {
        let named = |list: &[String]| !list.is_empty() && list.iter().any(|k| schema.kind_is(kind, k));
        match self {
            End::Source => named(&lt.from),
            End::Target => named(&lt.to),
            End::Either => named(&lt.from) || named(&lt.to),
        }
    }

    /// What a refusal says of an object's links of `rel` after the commit,
    /// in the words of this end: `"ticket:t would have 3 owns links"`. Of an
    /// object the writer may not read (`who` is `None`) it says neither the
    /// id nor the count (D10): `"another object you cannot read would have
    /// too many owns links"`, with `too` naming the direction. Without a
    /// count (`n` is `None`: a counted link ends at an object the writer may
    /// not read) it names the object alone: `"ticket:t would have too many
    /// owns links"`.
    fn would_have(self, who: Option<&str>, n: Option<i64>, too: &str, rel: &str) -> String {
        let (who, n) = match (who, n) {
            (Some(id), Some(n)) => (id, n.to_string()),
            (Some(id), None) => (id, format!("too {too}")),
            (None, _) => (HIDDEN, format!("too {too}")),
        };
        match self {
            End::Source => format!("{who} would have {n} {rel} links"),
            End::Target => format!("{who} would be the target of {n} {rel} links"),
            End::Either => format!("{who} would take part in {n} {rel} links"),
        }
    }
}

/// The bounds `lt` declares, each with the end whose links it counts and
/// its field name: `card` at the source (at either end for a symmetric
/// type), `inverse_card` at the target.
pub(crate) fn bounds(lt: &LinkType) -> Vec<(End, &'static str, Card)> {
    if lt.symmetric {
        lt.card.map(|c| (End::Either, "card", c)).into_iter().collect()
    } else {
        [(End::Source, "card", lt.card), (End::Target, "inverse_card", lt.inverse_card)]
            .into_iter()
            .filter_map(|(end, field, card)| card.map(|c| (end, field, c)))
            .collect()
    }
}

/// The bounds of `lt` on the delta of the commit (D3): an object the commit
/// creates (a stored one it deleted and wrote again included,
/// [`Stage::before`]) is held to the plain bounds; one that existed before
/// is refused
/// only when the commit pushes it further past a bound, above the maximum
/// with more links than before (`card_max`) or below the minimum with fewer
/// (`card_min`), so an acknowledged violator can be repaired step by step.
/// Links removed because their other end was deleted count.
fn judge_card(schema: &Schema, st: &Stage<'_>, p: &Principal, lt: &LinkType) -> Result<()> {
    let rel = lt.name.as_str();
    for (end, field, card) in bounds(lt) {
        // Net links of the type the commit adds (+) or removes (-) at each object.
        let mut delta: BTreeMap<&str, i64> = BTreeMap::new();
        let added = st.link_put.keys().filter(|k| k.1 == rel && st.g.get_link(&k.0, &k.1, &k.2).is_none());
        for key in added {
            for id in end.of(key) {
                *delta.entry(id).or_default() += 1;
            }
        }
        for key in st.link_del.iter().filter(|k| k.1 == rel) {
            for id in end.of(key) {
                *delta.entry(id).or_default() -= 1;
            }
        }
        let mut judged: BTreeSet<&str> = delta.keys().copied().collect();
        judged.extend(
            st.ents
                .values()
                .flatten()
                .filter(|e| st.before(&e.id).is_none() && end.allows(schema, lt, &e.kind))
                .map(|e| e.id.as_str()),
        );
        for id in judged {
            // A deleted object holds no links and is held to no bound.
            let Some(e) = st.entity(id) else { continue };
            let created = st.before(id).is_none();
            let net = delta.get(id).copied().unwrap_or(0);
            let after = end.count(st.g, id, rel) + net;
            if let Some(max) = card.max
                && after > i64::from(max)
                && (created || net > 0)
            {
                let said = end.would_have(readable(p, e, st.g), shown_count(st, p, end, id, rel, after), "many", rel);
                return Err(Error::violation("card_max", format!("{said}; {field} {card} allows at most {max}")));
            }
            if after < i64::from(card.min) && (created || net < 0) && end.allows(schema, lt, &e.kind) {
                let said = end.would_have(readable(p, e, st.g), shown_count(st, p, end, id, rel, after), "few", rel);
                return Err(Error::violation(
                    "card_min",
                    format!("{said}; {field} {card} needs at least {}", card.min),
                ));
            }
        }
    }
    Ok(())
}

/// `after`, the count of `id`'s links of `rel` at `end` once the commit
/// lands, when `p` may read every object those links end at; else `None`:
/// the count would tell of links to objects `p` may not read (D10).
fn shown_count(st: &Stage<'_>, p: &Principal, end: End, id: &str, rel: &str, after: i64) -> Option<i64> {
    let g = st.g;
    let gone: HashSet<(&str, &str)> =
        st.link_del.iter().filter(|k| k.1 == rel).map(|k| (k.0.as_str(), k.2.as_str())).collect();
    let out = g.out_edges(id).iter().filter(|(r, _)| r == rel).map(|(_, to)| (id, to.as_str()));
    let inc = g.in_edges(id).iter().filter(|(r, _)| r == rel).map(|(_, from)| (from.as_str(), id));
    let stored: Vec<(&str, &str)> = match end {
        End::Source => out.collect(),
        End::Target => inc.collect(),
        End::Either => out.chain(inc).collect(),
    };
    let added = st
        .link_put
        .keys()
        .filter(|k| k.1 == rel && g.get_link(&k.0, &k.1, &k.2).is_none() && end.of(k).any(|at| at == id))
        .map(|k| (k.0.as_str(), k.2.as_str()));
    let may_read = |end_id: &str| st.entity(end_id).is_some_and(|e| policy::visible(p, e, g));
    let mut counted = stored.into_iter().filter(|link| !gone.contains(link)).chain(added);
    counted.all(|(from, to)| may_read(from) && may_read(to)).then_some(after)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::canonical;

    #[test]
    fn unique_values_compare_by_canonical_text() {
        // A timestamp is its instant, written as a date or in milliseconds...
        assert_eq!(canonical(&json!("2026-01-01"), true), "1767225600000");
        assert_eq!(canonical(&json!("2026-01-01T00:00:00Z"), true), "1767225600000");
        assert_eq!(canonical(&json!(1_767_225_600_000_i64), true), "1767225600000");
        // ...unless it names none, and stays as written.
        assert_eq!(canonical(&json!("next friday"), true), "next friday");
        // Everything else is its text, case-sensitively.
        assert_eq!(canonical(&json!("2026-01-01"), false), "2026-01-01");
        assert_eq!(canonical(&json!(42), false), "42");
        assert_eq!(canonical(&json!(true), false), "true");
        assert_ne!(canonical(&json!("Ada"), false), canonical(&json!("ada"), false));
    }
}
