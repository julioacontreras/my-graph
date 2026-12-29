//! In-memory property graph for a single schema.
//!
//! All mutations go through [`Graph::apply`], which takes a [`Change`] and
//! returns its inverse. The same `Change` records serve as redo entries for the
//! WAL and as undo entries for rollback.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use crate::adjacency::{AdjacencyList, Adjacents};
use crate::cow_map::CowMap;
use crate::error::{MyGraphError, Result};
use crate::path_cache::{CachedPaths, PathKey, SharedPathCache};
use crate::props::{KeyInterner, Properties};
use crate::slots::{IdBits, Slots};
use crate::strategy::{StrategyState, Tier, Tuning};
use crate::value::{NodeValue, PropertyMap, RelationshipValue, Value, MAX_VALUE_NESTING};

pub type NodeId = u64;
pub type RelId = u64;
pub type LabelId = u32;
pub type RelTypeId = u32;
pub type SchemaId = u32;

/// Hasher for integer ids. Ids are allocated sequentially, so a single
/// multiplication spreads them well and is far cheaper than SipHash. Not
/// meant for keys an attacker chooses.
#[derive(Debug, Clone, Copy, Default)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(*b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }
}

/// A hash map keyed by node or relationship ids.
pub type IdMap<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;
/// A hash set of node or relationship ids.
pub type IdSet<K> = HashSet<K, BuildHasherDefault<IdHasher>>;

/// Maps label / relationship-type names to compact ids. Copies share it until
/// one of them adds a name.
#[derive(Debug, Clone, Default)]
pub struct Interner(Arc<Names>);

#[derive(Debug, Clone, Default)]
struct Names {
    names: Vec<String>,
    ids: HashMap<String, u32>,
}

impl Interner {
    pub fn intern(&mut self, name: &str) -> u32 {
        if let Some(id) = self.get(name) {
            return id;
        }
        let new = Arc::make_mut(&mut self.0);
        let id = new.names.len() as u32;
        new.names.push(name.to_string());
        new.ids.insert(name.to_string(), id);
        id
    }

    pub fn get(&self, name: &str) -> Option<u32> {
        self.0.ids.get(name).copied()
    }

    pub fn name(&self, id: u32) -> &str {
        &self.0.names[id as usize]
    }
}

/// The largest id of a node or relationship: adjacency lists store 48 bits.
pub const MAX_ID: u64 = (1 << 48) - 1;

#[derive(Debug, Clone)]
pub struct Node {
    /// Shared by all the nodes with the same labels.
    pub labels: Arc<[LabelId]>,
    pub properties: Properties,
    pub created_at: u64,
    pub updated_at: u64,
    outgoing: AdjacencyList,
    incoming: AdjacencyList,
    /// The length of both lists: searches ask for it at every node.
    degree: usize,
}

/// One entry of a node's adjacency list. It repeats the relationship's type
/// and the node at its other end, so traversals can filter by type and move
/// to the neighbour without looking the relationship up. Packed in 16 bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adjacent {
    rel: PackedPair,
    pub rel_type: RelTypeId,
}

impl Adjacent {
    pub fn new(rel: RelId, other: NodeId, rel_type: RelTypeId) -> Self {
        Adjacent { rel: PackedPair::new(rel, other), rel_type }
    }

    #[inline]
    pub fn rel(&self) -> RelId {
        self.rel.first()
    }

    /// The node at the other end (the node itself for a self-loop).
    #[inline]
    pub fn other(&self) -> NodeId {
        self.rel.second()
    }
}

/// Two ids of 48 bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PackedPair {
    low: [u32; 2],
    high: [u16; 2],
}

impl PackedPair {
    fn new(a: u64, b: u64) -> Self {
        debug_assert!(a <= MAX_ID && b <= MAX_ID);
        PackedPair { low: [a as u32, b as u32], high: [(a >> 32) as u16, (b >> 32) as u16] }
    }

    #[inline]
    fn first(&self) -> u64 {
        u64::from(self.high[0]) << 32 | u64::from(self.low[0])
    }

    #[inline]
    fn second(&self) -> u64 {
        u64::from(self.high[1]) << 32 | u64::from(self.low[1])
    }
}

impl Node {
    /// Relationships starting at this node, in creation order.
    pub fn outgoing(&self) -> Adjacents<'_> {
        self.outgoing.view()
    }

    /// Relationships ending at this node, in creation order.
    pub fn incoming(&self) -> Adjacents<'_> {
        self.incoming.view()
    }

    pub fn degree(&self) -> usize {
        self.degree
    }
}

#[derive(Debug, Clone)]
pub struct Relationship {
    ends: PackedPair,
    pub rel_type: RelTypeId,
    pub properties: Properties,
}

impl Relationship {
    pub fn start_node(&self) -> NodeId {
        self.ends.first()
    }

    pub fn end_node(&self) -> NodeId {
        self.ends.second()
    }
}

/// An atomic, invertible graph mutation. Names (not interned ids) are used so
/// records stay meaningful outside the in-memory graph (WAL, replication).
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    CreateNode {
        id: NodeId,
        labels: Vec<String>,
        properties: PropertyMap,
        created_at: u64,
        updated_at: u64,
    },
    DeleteNode {
        id: NodeId,
    },
    CreateRelationship {
        id: RelId,
        start: NodeId,
        end: NodeId,
        rel_type: String,
        properties: PropertyMap,
    },
    DeleteRelationship {
        id: RelId,
    },
    /// `value: None` removes the property. `ts` becomes the node's `updated_at`.
    SetNodeProperty {
        id: NodeId,
        key: String,
        value: Option<Value>,
        ts: u64,
    },
    SetRelationshipProperty {
        id: RelId,
        key: String,
        value: Option<Value>,
    },
    AddLabel {
        id: NodeId,
        label: String,
        ts: u64,
    },
    RemoveLabel {
        id: NodeId,
        label: String,
        ts: u64,
    },
    /// Creates an equality index on `(label, key)` and fills it from existing nodes.
    CreateIndex {
        name: String,
        label: String,
        key: String,
    },
    DropIndex {
        label: String,
        key: String,
    },
    /// Creates a constraint on `(label, key)` after checking the existing nodes.
    /// A `Unique` constraint needs a property index on the same pair.
    CreateConstraint {
        name: String,
        label: String,
        key: String,
        kind: ConstraintKind,
        /// The index was created for this constraint and is dropped with it.
        owns_index: bool,
    },
    DropConstraint {
        name: String,
    },
}

/// What a constraint requires of the nodes carrying its label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConstraintKind {
    /// No two nodes share a value of the property.
    Unique,
    /// Every node has the property.
    NotNull,
}

impl ConstraintKind {
    /// Name used by `SHOW CONSTRAINTS`.
    pub fn as_str(self) -> &'static str {
        match self {
            ConstraintKind::Unique => "UNIQUE",
            ConstraintKind::NotNull => "NOT NULL",
        }
    }
}

/// A constraint, as listed by `SHOW CONSTRAINTS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConstraintInfo {
    pub name: String,
    pub label: String,
    pub key: String,
    pub kind: ConstraintKind,
    pub owns_index: bool,
}

/// Sortable form of an indexable property value. Values that are equal under
/// Cypher equality map to the same key (`1` and `1.0` included). Lists, maps,
/// byte arrays and NaN are not indexed; lookups with them fall back to a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexKey {
    Bool(bool),
    Int(i64),
    Float(u64),
    Str(Arc<str>),
}

impl IndexKey {
    pub fn from_value(v: &Value) -> Option<IndexKey> {
        Some(match v {
            Value::Boolean(b) => IndexKey::Bool(*b),
            Value::Integer(i) => IndexKey::Int(*i),
            Value::Float(f) => Self::from_float(*f)?,
            Value::String(s) => IndexKey::Str(s.as_str().into()),
            _ => return None,
        })
    }

    pub fn from_float(f: f64) -> Option<IndexKey> {
        if f.is_nan() {
            return None;
        }
        // i64::MIN as f64 is exact; i64::MAX as f64 rounds up to 2^63, which is out of range
        if f.fract() == 0.0 && f >= i64::MIN as f64 && f < i64::MAX as f64 {
            return Some(IndexKey::Int(f as i64));
        }
        Some(IndexKey::Float(f.to_bits()))
    }

    /// Integers and floats share a rank: Cypher compares them with each other.
    fn rank(&self) -> u8 {
        match self {
            IndexKey::Bool(_) => 0,
            IndexKey::Int(_) | IndexKey::Float(_) => 1,
            IndexKey::Str(_) => 2,
        }
    }

    fn number(&self) -> f64 {
        match self {
            IndexKey::Int(i) => *i as f64,
            IndexKey::Float(bits) => f64::from_bits(*bits),
            IndexKey::Bool(_) | IndexKey::Str(_) => f64::NAN,
        }
    }
}

/// Booleans, then numbers, then strings. Numbers are ordered as `f64`, like
/// Cypher compares an integer with a float; keys that share an `f64` are the
/// integers in order and then the float.
impl Ord for IndexKey {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (IndexKey::Bool(a), IndexKey::Bool(b)) => a.cmp(b),
            (IndexKey::Str(a), IndexKey::Str(b)) => a.cmp(b),
            (IndexKey::Int(a), IndexKey::Int(b)) => a.cmp(b),
            (IndexKey::Int(_) | IndexKey::Float(_), IndexKey::Int(_) | IndexKey::Float(_)) => {
                let is_float = |k: &IndexKey| matches!(k, IndexKey::Float(_));
                self.number().total_cmp(&other.number()).then(is_float(self).cmp(&is_float(other)))
            }
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for IndexKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A range of property values, for [`Graph::nodes_by_range`].
#[derive(Debug, Clone, PartialEq)]
pub enum ValueRange {
    /// From `low` to `high`; a missing side is open. Bounds are inclusive.
    Between { low: Option<Value>, high: Option<Value> },
    /// Strings starting with this one.
    Prefix(String),
}

impl ValueRange {
    /// The first and last key of the range (`None`: up to the last string).
    /// The outer `None` means the index cannot answer; the inner one, that no
    /// value is in the range.
    #[allow(clippy::type_complexity)]
    fn keys(&self) -> Option<Option<(IndexKey, Option<IndexKey>)>> {
        let (low, high) = match self {
            ValueRange::Prefix(p) => return Some(Some((IndexKey::Str(p.as_str().into()), None))),
            ValueRange::Between { low, high } => (low, high),
        };
        if [low, high].into_iter().flatten().any(Value::is_null) {
            return Some(None); // comparing with null never holds
        }
        let key = |v: &Option<Value>| match v {
            None => Some(None),
            Some(v) => IndexKey::from_value(v).map(Some),
        };
        let (low, high) = (key(low)?, key(high)?);
        let rank = low.as_ref().or(high.as_ref())?.rank();
        if high.as_ref().is_some_and(|h| h.rank() != rank) {
            return Some(None); // values of different types do not compare
        }
        // Several integers beyond 2^53 share one f64, so a number bound is
        // widened to take in every key with its f64.
        let float = |f: f64| IndexKey::Float(f.to_bits());
        let (low, high) = match rank {
            0 => (low.unwrap_or(IndexKey::Bool(false)), Some(high.unwrap_or(IndexKey::Bool(true)))),
            1 => (
                float(low.map_or(f64::NEG_INFINITY, |k| k.number().next_down())),
                Some(float(high.map_or(f64::INFINITY, |k| k.number()))),
            ),
            _ => (low.unwrap_or(IndexKey::Str("".into())), high),
        };
        Some(high.as_ref().is_none_or(|h| low <= *h).then_some((low, high)))
    }
}

/// The nodes holding one indexed value. Most indexed keys are unique, so a
/// single id is stored inline instead of in a set (one block each). Small, so
/// that searching an index reads little memory.
#[derive(Debug, Clone)]
enum Postings {
    One(NodeId),
    Many(Box<IdBits>),
}

impl Postings {
    fn insert(&mut self, id: NodeId) {
        match self {
            Postings::One(x) if *x == id => {}
            Postings::One(x) => {
                let mut set = IdBits::default();
                set.insert(*x);
                set.insert(id);
                *self = Postings::Many(Box::new(set));
            }
            Postings::Many(set) => {
                set.insert(id);
            }
        }
    }

    /// Removes `id`; returns `true` when no id is left.
    fn remove(&mut self, id: NodeId) -> bool {
        match self {
            Postings::One(x) => *x == id,
            Postings::Many(set) => {
                set.remove(id);
                match set.len() {
                    0 => true,
                    1 => {
                        let last = set.iter().next().expect("len 1");
                        *self = Postings::One(last);
                        false
                    }
                    _ => false,
                }
            }
        }
    }

    fn len(&self) -> usize {
        match self {
            Postings::One(_) => 1,
            Postings::Many(set) => set.len(),
        }
    }

    /// Ids in ascending order.
    fn to_vec(&self) -> Vec<NodeId> {
        match self {
            Postings::One(x) => vec![*x],
            Postings::Many(set) => set.to_vec(),
        }
    }
}

/// An equality and range index over one `(label, property)` pair.
#[derive(Debug, Clone, Default)]
struct PropIndex {
    name: String,
    entries: CowMap<IndexKey, Postings>,
}

impl PropIndex {
    fn insert(&mut self, value: &Value, id: NodeId) {
        if let Some(k) = IndexKey::from_value(value) {
            if self.entries.contains_key(&k) {
                self.entries.get_mut(&k).expect("checked").insert(id);
            } else {
                self.entries.insert(k, Postings::One(id));
            }
        }
    }

    fn remove(&mut self, value: &Value, id: NodeId) {
        if let Some(k) = IndexKey::from_value(value) {
            if self.entries.get_mut(&k).is_some_and(|p| p.remove(id)) {
                self.entries.remove(&k);
            }
        }
    }

    /// The postings of the values in `range`, in value order. `None` when the
    /// index cannot answer.
    fn range<'a>(&'a self, range: &'a ValueRange) -> Option<impl Iterator<Item = &'a Postings> + 'a> {
        let keys = range.keys()?;
        let within = keys.map(|(low, high)| {
            self.entries.iter_from(&low).take_while(move |(k, _)| high.as_ref().is_none_or(|h| *k <= h))
        });
        let in_prefix = move |k: &IndexKey| match (range, k) {
            (ValueRange::Prefix(p), IndexKey::Str(s)) => s.starts_with(p.as_str()),
            _ => true,
        };
        Some(within.into_iter().flatten().take_while(move |(k, _)| in_prefix(k)).map(|(_, p)| p))
    }
}

/// The property indexes of each label, so node changes find theirs quickly.
type PropIndexes = CowMap<LabelId, Arc<BTreeMap<String, PropIndex>>>;

/// The index on `(label, key)`, to change it.
fn index_mut<'a>(indexes: &'a mut PropIndexes, label: LabelId, key: &str) -> Option<&'a mut PropIndex> {
    if !indexes.get(&label)?.contains_key(key) {
        return None; // nothing to copy
    }
    Arc::make_mut(indexes.get_mut(&label)?).get_mut(key)
}

/// Calls `f` with every index of `label` and the value `props` has for it.
fn for_each_index(indexes: &mut PropIndexes, label: LabelId, props: &Properties, f: impl Fn(&mut PropIndex, &Value)) {
    if !indexes.get(&label).is_some_and(|m| m.keys().any(|key| props.contains_key(key))) {
        return; // nothing to copy
    }
    for (key, idx) in Arc::make_mut(indexes.get_mut(&label).expect("checked")) {
        if let Some(v) = props.get(key) {
            f(idx, v);
        }
    }
}

/// Description of an index, as listed by `SHOW INDEXES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    pub name: String,
    pub label: String,
    pub key: String,
    pub entries: usize,
}

/// Cloning a graph is cheap: the copies share what neither has changed since.
#[derive(Debug, Clone)]
pub struct Graph {
    schema_id: SchemaId,
    nodes: Slots<Node>,
    relationships: Slots<Relationship>,
    labels: Interner,
    rel_types: Interner,
    prop_keys: KeyInterner,
    /// One list for each combination of labels in use, shared by its nodes.
    label_sets: Arc<HashSet<Arc<[LabelId]>>>,
    label_index: CowMap<LabelId, IdBits>,
    /// Relationship ids by type (automatic, like the label index).
    rel_type_index: CowMap<RelTypeId, IdBits>,
    prop_index: PropIndexes,
    /// Constraints by name.
    constraints: Arc<BTreeMap<String, ConstraintInfo>>,
    /// Results of shortest-path searches, kept valid by [`Graph::apply`].
    path_cache: SharedPathCache,
    strategy: Arc<StrategyState>,
}

fn node_not_found(id: NodeId) -> MyGraphError {
    MyGraphError::NotFound(format!("node {id}"))
}

fn rel_not_found(id: RelId) -> MyGraphError {
    MyGraphError::NotFound(format!("relationship {id}"))
}

fn check_id(id: u64) -> Result<()> {
    if id > MAX_ID {
        return Err(MyGraphError::Execution(format!("id {id} is too large")));
    }
    Ok(())
}

fn check_storable(key: &str, value: &Value) -> Result<()> {
    // checked first: the other check walks the whole value
    if value.nests_deeper_than(MAX_VALUE_NESTING) {
        Err(MyGraphError::Type(format!(
            "property `{key}` cannot store lists and maps nested more than {MAX_VALUE_NESTING} levels deep"
        )))
    } else if value.is_storable() {
        Ok(())
    } else {
        Err(MyGraphError::Type(format!("property `{key}` cannot store a value of type {}", value.type_name())))
    }
}

/// Drops `null` entries (a null property is an absent property) and validates types.
fn clean_properties(props: &PropertyMap) -> Result<PropertyMap> {
    let mut out = PropertyMap::new();
    for (k, v) in props {
        if v.is_null() {
            continue;
        }
        check_storable(k, v)?;
        out.insert(k.clone(), v.clone());
    }
    Ok(out)
}

fn normalize_value(key: &str, value: &Option<Value>) -> Result<Option<Value>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            check_storable(key, v)?;
            Ok(Some(v.clone()))
        }
    }
}

impl Graph {
    pub fn new(schema_id: SchemaId) -> Self {
        Graph {
            schema_id,
            nodes: Slots::default(),
            relationships: Slots::default(),
            labels: Interner::default(),
            rel_types: Interner::default(),
            prop_keys: KeyInterner::default(),
            label_sets: Arc::default(),
            label_index: CowMap::default(),
            rel_type_index: CowMap::default(),
            prop_index: CowMap::default(),
            constraints: Arc::default(),
            path_cache: SharedPathCache::default(),
            strategy: Arc::default(),
        }
    }

    /// The cached answer to a shortest-path search, if still valid.
    pub fn cached_paths(&self, key: &PathKey) -> Option<CachedPaths> {
        self.path_cache.get(key)
    }

    /// Caches the answer to a shortest-path search run against this graph
    /// as it is now. Callers must only cache searches fully described by
    /// `key` (no relationship property filters, no excluded relationships).
    pub fn cache_paths(&self, key: PathKey, paths: CachedPaths) {
        self.path_cache.insert(key, paths);
    }

    /// Maximum number of cached shortest-path searches; 0 disables the cache.
    /// Takes `&self` so read-only queries can apply the configured size.
    pub fn set_path_cache_capacity(&self, entries: usize) {
        self.path_cache.set_capacity(entries);
    }

    /// (entries, hits, misses) of the shortest-path cache.
    pub fn path_cache_stats(&self) -> (usize, u64, u64) {
        self.path_cache.stats()
    }

    /// The size class of this graph, which decides the strategies it may use.
    pub fn tier(&self, tuning: &Tuning) -> Tier {
        self.strategy.tier(tuning, self.nodes.len() + self.relationships.len())
    }

    pub fn strategy(&self) -> &StrategyState {
        &self.strategy
    }

    /// Makes this copy the one that shortest-path searches are cached for:
    /// call it when it replaces the graph it was cloned from. Until then its
    /// changes do not touch the cache that both share.
    pub fn publish(&self) {
        self.path_cache.publish();
    }

    pub fn schema_id(&self) -> SchemaId {
        self.schema_id
    }

    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id)
    }

    pub fn relationship(&self, id: RelId) -> Option<&Relationship> {
        self.relationships.get(id)
    }

    /// Every node with its id, in id order.
    pub fn nodes(&self) -> impl Iterator<Item = (NodeId, &Node)> + '_ {
        self.nodes.iter()
    }

    /// The id of every node, in ascending order.
    pub fn node_ids(&self) -> Vec<NodeId> {
        self.nodes.ids()
    }

    /// Every relationship with its id, in id order (replaying them in this
    /// order rebuilds the same adjacency).
    pub fn relationships(&self) -> impl Iterator<Item = (RelId, &Relationship)> + '_ {
        self.relationships.iter()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn relationship_count(&self) -> usize {
        self.relationships.len()
    }

    pub fn label_id(&self, name: &str) -> Option<LabelId> {
        self.labels.get(name)
    }

    pub fn label_name(&self, id: LabelId) -> &str {
        self.labels.name(id)
    }

    pub fn rel_type_id(&self, name: &str) -> Option<RelTypeId> {
        self.rel_types.get(name)
    }

    pub fn rel_type_name(&self, id: RelTypeId) -> &str {
        self.rel_types.name(id)
    }

    /// Ids of the nodes carrying `label`, in ascending order (label index lookup).
    pub fn node_ids_with_label(&self, label: &str) -> Vec<NodeId> {
        self.labels.get(label).and_then(|l| self.label_index.get(&l)).map(IdBits::to_vec).unwrap_or_default()
    }

    /// Number of nodes carrying `label`.
    pub fn label_count(&self, label: &str) -> usize {
        self.labels.get(label).and_then(|l| self.label_index.get(&l)).map_or(0, IdBits::len)
    }

    /// Ids of the relationships of type `rel_type`, in ascending order.
    pub fn relationship_ids_with_type(&self, rel_type: &str) -> impl Iterator<Item = RelId> + '_ {
        self.rel_types.get(rel_type).and_then(|t| self.rel_type_index.get(&t)).into_iter().flat_map(IdBits::iter)
    }

    /// Number of relationships of type `rel_type`.
    pub fn rel_type_count(&self, rel_type: &str) -> usize {
        self.rel_types.get(rel_type).and_then(|t| self.rel_type_index.get(&t)).map_or(0, IdBits::len)
    }

    pub fn has_index(&self, label: &str, key: &str) -> bool {
        self.labels.get(label).and_then(|l| self.prop_index.get(&l)).is_some_and(|m| m.contains_key(key))
    }

    /// Ids of the nodes with `label` whose `key` equals `value`, in ascending
    /// order. `None` when there is no such index or `value` is not indexable,
    /// in which case the caller must scan.
    pub fn nodes_by_property(&self, label: &str, key: &str, value: &Value) -> Option<Vec<NodeId>> {
        let idx = self.labels.get(label).and_then(|l| self.prop_index.get(&l)).and_then(|m| m.get(key))?;
        if value.is_null() {
            return Some(Vec::new()); // `= null` never matches
        }
        // Integers and floats are compared as f64. Beyond 2^53 several integers
        // share one f64, so the hashed key could miss a match: scan instead.
        const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53
        match value {
            Value::Integer(i) if (*i as f64).abs() > EXACT => return None,
            Value::Float(f) if f.abs() >= EXACT => return None,
            _ => {}
        }
        let k = IndexKey::from_value(value)?;
        Some(idx.entries.get(&k).map(Postings::to_vec).unwrap_or_default())
    }

    /// How many ids [`Graph::nodes_by_property`] would return, without
    /// collecting them. `None` in the same cases.
    pub fn count_by_property(&self, label: &str, key: &str, value: &Value) -> Option<usize> {
        let idx = self.labels.get(label).and_then(|l| self.prop_index.get(&l)).and_then(|m| m.get(key))?;
        if value.is_null() {
            return Some(0);
        }
        const EXACT: f64 = 9_007_199_254_740_992.0; // 2^53, see nodes_by_property
        match value {
            Value::Integer(i) if (*i as f64).abs() > EXACT => return None,
            Value::Float(f) if f.abs() >= EXACT => return None,
            _ => {}
        }
        let k = IndexKey::from_value(value)?;
        Some(idx.entries.get(&k).map_or(0, Postings::len))
    }

    fn index_on(&self, label: &str, key: &str) -> Option<&PropIndex> {
        self.labels.get(label).and_then(|l| self.prop_index.get(&l)).and_then(|m| m.get(key))
    }

    /// Ids of the nodes with `label` whose `key` is in `range`, in ascending
    /// order. It may include a few just outside (bounds are inclusive and
    /// large integers are rounded), so the caller must check each node. `None`
    /// when there is no such index or a bound is not indexable.
    pub fn nodes_by_range(&self, label: &str, key: &str, range: &ValueRange) -> Option<Vec<NodeId>> {
        let mut ids = Vec::new();
        for p in self.index_on(label, key)?.range(range)? {
            match p {
                Postings::One(id) => ids.push(*id),
                Postings::Many(set) => ids.extend(set.iter()),
            }
        }
        ids.sort_unstable();
        Some(ids)
    }

    /// How many ids [`Graph::nodes_by_range`] would return. Stops counting
    /// once there are more than `max`. `None` in the same cases.
    pub fn count_by_range(&self, label: &str, key: &str, range: &ValueRange, max: usize) -> Option<usize> {
        let mut n = 0;
        for p in self.index_on(label, key)?.range(range)? {
            n += p.len();
            if n > max {
                break;
            }
        }
        Some(n)
    }

    /// Every property index, ordered by label then key.
    pub fn indexes(&self) -> Vec<IndexInfo> {
        let mut out: Vec<IndexInfo> = self
            .prop_index
            .iter()
            .flat_map(|(l, m)| {
                m.iter().map(|(k, idx)| IndexInfo {
                    name: idx.name.clone(),
                    label: self.labels.name(*l).to_string(),
                    key: k.clone(),
                    entries: idx.entries.iter().map(|(_, p)| p.len()).sum(),
                })
            })
            .collect();
        out.sort_by(|a, b| (&a.label, &a.key).cmp(&(&b.label, &b.key)));
        out
    }

    /// The `(label, key)` of the index called `name`.
    pub fn index_by_name(&self, name: &str) -> Option<(String, String)> {
        self.indexes().into_iter().find(|i| i.name == name).map(|i| (i.label, i.key))
    }

    /// Every constraint, ordered by name.
    pub fn constraints(&self) -> Vec<ConstraintInfo> {
        self.constraints.values().cloned().collect()
    }

    pub fn constraint(&self, name: &str) -> Option<&ConstraintInfo> {
        self.constraints.get(name)
    }

    /// The name of a constraint of `kind` on `(label, key)`, if there is one.
    pub fn constraint_on(&self, label: &str, key: &str, kind: ConstraintKind) -> Option<&str> {
        self.constraints.values().find(|c| c.label == label && c.key == key && c.kind == kind).map(|c| c.name.as_str())
    }

    /// Names of the labels that at least one node carries, sorted.
    pub fn label_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .label_index
            .iter()
            .filter(|(_, set)| !set.is_empty())
            .map(|(l, _)| self.labels.name(*l).to_string())
            .collect();
        out.sort();
        out
    }

    /// Names of the relationship types that at least one relationship has, sorted.
    pub fn rel_type_names(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .rel_type_index
            .iter()
            .filter(|(_, set)| !set.is_empty())
            .map(|(t, _)| self.rel_types.name(*t).to_string())
            .collect();
        out.sort();
        out
    }

    /// Every property key ever stored in this graph, sorted.
    pub fn property_keys(&self) -> Vec<String> {
        let mut out: Vec<String> = self.prop_keys.names().map(str::to_string).collect();
        out.sort();
        out
    }

    /// Checks the constraints against the nodes touched by `changes` (the
    /// changes of one statement). Checking after the whole statement lets a
    /// statement swap two unique values.
    pub fn check_constraints(&self, changes: &[Change]) -> Result<()> {
        if self.constraints.is_empty() {
            return Ok(());
        }
        let mut seen: IdSet<NodeId> = IdSet::default();
        for change in changes {
            let id = match change {
                Change::CreateNode { id, .. } | Change::SetNodeProperty { id, .. } | Change::AddLabel { id, .. } => *id,
                _ => continue,
            };
            if !seen.insert(id) {
                continue;
            }
            let Some(node) = self.nodes.get(id) else { continue };
            for c in self.constraints.values() {
                let Some(lid) = self.labels.get(&c.label) else { continue };
                if node.labels.contains(&lid) {
                    self.check_node(c, lid, id, node.properties.get(&c.key))?;
                }
            }
        }
        Ok(())
    }

    /// Checks one node against one constraint on its label.
    fn check_node(&self, c: &ConstraintInfo, lid: LabelId, id: NodeId, value: Option<&Value>) -> Result<()> {
        let violation = |what: String| {
            Err(MyGraphError::ConstraintViolation(format!(
                "node {id} {what} (constraint `{}`: :{}({}) {})",
                c.name,
                c.label,
                c.key,
                c.kind.as_str()
            )))
        };
        match (c.kind, value) {
            (ConstraintKind::NotNull, None) => violation(format!("has no property `{}`", c.key)),
            (ConstraintKind::NotNull, Some(_)) | (ConstraintKind::Unique, None) => Ok(()),
            (ConstraintKind::Unique, Some(v)) => {
                let Some(k) = IndexKey::from_value(v) else {
                    return violation(format!(
                        "has a {} in `{}`, which a unique constraint cannot check",
                        v.type_name(),
                        c.key
                    ));
                };
                let shared = self
                    .prop_index
                    .get(&lid)
                    .and_then(|m| m.get(&c.key))
                    .and_then(|idx| idx.entries.get(&k))
                    .map_or(0, Postings::len);
                if shared > 1 {
                    return violation(format!("has the value {v} in `{}`, which another node already has", c.key));
                }
                Ok(())
            }
        }
    }

    /// The shared list of `labels`.
    fn label_set(&mut self, labels: &[LabelId]) -> Arc<[LabelId]> {
        if let Some(set) = self.label_sets.get(labels) {
            return Arc::clone(set);
        }
        let set: Arc<[LabelId]> = labels.into();
        Arc::make_mut(&mut self.label_sets).insert(Arc::clone(&set));
        set
    }

    fn set_labels(&mut self, id: NodeId, labels: &[LabelId]) {
        let labels = self.label_set(labels);
        if let Some(node) = self.nodes.get_mut(id) {
            node.labels = labels;
        }
    }

    fn index_node(&mut self, label: LabelId, id: NodeId) {
        let Some(node) = self.nodes.get(id) else { return };
        for_each_index(&mut self.prop_index, label, &node.properties, |idx, v| idx.insert(v, id));
    }

    fn unindex_node(&mut self, label: LabelId, id: NodeId, props: &Properties) {
        for_each_index(&mut self.prop_index, label, props, |idx, v| idx.remove(v, id));
    }

    pub fn node_has_label(&self, node: &Node, label: &str) -> bool {
        self.labels.get(label).is_some_and(|l| node.labels.contains(&l))
    }

    pub fn node_label_names(&self, node: &Node) -> Vec<String> {
        node.labels.iter().map(|l| self.labels.name(*l).to_string()).collect()
    }

    pub fn node_value(&self, id: NodeId) -> Option<NodeValue> {
        self.nodes.get(id).map(|n| NodeValue {
            id,
            labels: self.node_label_names(n),
            properties: n.properties.to_map(),
        })
    }

    pub fn relationship_value(&self, id: RelId) -> Option<RelationshipValue> {
        self.relationships.get(id).map(|r| RelationshipValue {
            id,
            start_node: r.start_node(),
            end_node: r.end_node(),
            rel_type: self.rel_types.name(r.rel_type).to_string(),
            properties: r.properties.to_map(),
        })
    }

    /// [`Change::DeleteNode`], returning what was deleted.
    pub(crate) fn delete_node(&mut self, id: NodeId) -> Result<Node> {
        let node = self.nodes.get(id).ok_or_else(|| node_not_found(id))?;
        if node.degree() > 0 {
            return Err(MyGraphError::Execution(format!(
                "cannot delete node {id} because it still has relationships; use DETACH DELETE"
            )));
        }
        let node = self.nodes.remove(id).expect("checked above");
        for l in node.labels.iter() {
            if let Some(set) = self.label_index.get_mut(l) {
                set.remove(id);
            }
            self.unindex_node(*l, id, &node.properties);
        }
        Ok(node)
    }

    /// [`Change::DeleteRelationship`], returning what was deleted.
    pub(crate) fn delete_relationship(&mut self, id: RelId) -> Result<Relationship> {
        let rel = self.relationships.remove(id).ok_or_else(|| rel_not_found(id))?;
        if let Some(n) = self.nodes.get_mut(rel.start_node()) {
            n.outgoing.remove(id);
            n.degree -= 1;
        }
        if let Some(n) = self.nodes.get_mut(rel.end_node()) {
            n.incoming.remove(id);
            n.degree -= 1;
        }
        if let Some(set) = self.rel_type_index.get_mut(&rel.rel_type) {
            set.remove(id);
        }
        self.path_cache.relationship_deleted(id);
        Ok(rel)
    }

    /// Applies a change and returns its inverse, or `None` when the change was a no-op.
    pub fn apply(&mut self, change: &Change) -> Result<Option<Change>> {
        match change {
            Change::CreateNode { id, labels, properties, created_at, updated_at } => {
                check_id(*id)?;
                if self.nodes.contains(*id) {
                    return Err(MyGraphError::AlreadyExists(format!("node {id}")));
                }
                let properties = Properties::from_map(clean_properties(properties)?, &mut self.prop_keys);
                let mut label_ids = Vec::with_capacity(labels.len());
                for name in labels {
                    let lid = self.labels.intern(name);
                    if !label_ids.contains(&lid) {
                        label_ids.push(lid);
                        self.label_index.get_or_default(lid).insert(*id);
                    }
                }
                let label_ids = self.label_set(&label_ids);
                self.nodes.insert(
                    *id,
                    Node {
                        labels: Arc::clone(&label_ids),
                        properties,
                        created_at: *created_at,
                        updated_at: *updated_at,
                        outgoing: AdjacencyList::Empty,
                        incoming: AdjacencyList::Empty,
                        degree: 0,
                    },
                );
                for l in label_ids.iter() {
                    self.index_node(*l, *id);
                }
                Ok(Some(Change::DeleteNode { id: *id }))
            }
            Change::DeleteNode { id } => {
                let node = self.delete_node(*id)?;
                Ok(Some(Change::CreateNode {
                    id: *id,
                    labels: node.labels.iter().map(|l| self.labels.name(*l).to_string()).collect(),
                    properties: node.properties.into_map(),
                    created_at: node.created_at,
                    updated_at: node.updated_at,
                }))
            }
            Change::CreateRelationship { id, start, end, rel_type, properties } => {
                check_id(*id)?;
                if self.relationships.contains(*id) {
                    return Err(MyGraphError::AlreadyExists(format!("relationship {id}")));
                }
                if !self.nodes.contains(*start) {
                    return Err(node_not_found(*start));
                }
                if !self.nodes.contains(*end) {
                    return Err(node_not_found(*end));
                }
                let properties = Properties::from_map(clean_properties(properties)?, &mut self.prop_keys);
                let type_id = self.rel_types.intern(rel_type);
                let adj = |other| Adjacent::new(*id, other, type_id);
                let node = self.nodes.get_mut(*start).expect("checked");
                node.outgoing.push(adj(*end));
                node.degree += 1;
                let node = self.nodes.get_mut(*end).expect("checked");
                node.incoming.push(adj(*start));
                node.degree += 1;
                self.rel_type_index.get_or_default(type_id).insert(*id);
                self.path_cache.relationship_created(type_id);
                self.relationships
                    .insert(*id, Relationship { ends: PackedPair::new(*start, *end), rel_type: type_id, properties });
                Ok(Some(Change::DeleteRelationship { id: *id }))
            }
            Change::DeleteRelationship { id } => {
                let rel = self.delete_relationship(*id)?;
                Ok(Some(Change::CreateRelationship {
                    id: *id,
                    start: rel.start_node(),
                    end: rel.end_node(),
                    rel_type: self.rel_types.name(rel.rel_type).to_string(),
                    properties: rel.properties.into_map(),
                }))
            }
            Change::SetNodeProperty { id, key, value, ts } => {
                let value = normalize_value(key, value)?;
                let node = self.nodes.get_mut(*id).ok_or_else(|| node_not_found(*id))?;
                let old = match &value {
                    Some(v) => node.properties.insert(key, v.clone(), &mut self.prop_keys),
                    None => node.properties.remove(key, &mut self.prop_keys),
                };
                let old_ts = std::mem::replace(&mut node.updated_at, *ts);
                for l in node.labels.iter() {
                    if let Some(idx) = index_mut(&mut self.prop_index, *l, key) {
                        if let Some(o) = &old {
                            idx.remove(o, *id);
                        }
                        if let Some(v) = &value {
                            idx.insert(v, *id);
                        }
                    }
                }
                Ok(Some(Change::SetNodeProperty { id: *id, key: key.clone(), value: old, ts: old_ts }))
            }
            Change::SetRelationshipProperty { id, key, value } => {
                let value = normalize_value(key, value)?;
                let rel = self.relationships.get_mut(*id).ok_or_else(|| rel_not_found(*id))?;
                let old = match &value {
                    Some(v) => rel.properties.insert(key, v.clone(), &mut self.prop_keys),
                    None => rel.properties.remove(key, &mut self.prop_keys),
                };
                let rel_type = rel.rel_type;
                self.path_cache.relationship_property_set(*id, rel_type, key, old.as_ref(), value.as_ref());
                Ok(Some(Change::SetRelationshipProperty { id: *id, key: key.clone(), value: old }))
            }
            Change::AddLabel { id, label, ts } => {
                let node = self.nodes.get_mut(*id).ok_or_else(|| node_not_found(*id))?;
                let lid = self.labels.intern(label);
                if node.labels.contains(&lid) {
                    return Ok(None);
                }
                let labels: Vec<LabelId> = node.labels.iter().copied().chain([lid]).collect();
                let old_ts = std::mem::replace(&mut node.updated_at, *ts);
                self.set_labels(*id, &labels);
                self.label_index.get_or_default(lid).insert(*id);
                self.index_node(lid, *id);
                Ok(Some(Change::RemoveLabel { id: *id, label: label.clone(), ts: old_ts }))
            }
            Change::RemoveLabel { id, label, ts } => {
                let node = self.nodes.get_mut(*id).ok_or_else(|| node_not_found(*id))?;
                let Some(lid) = self.labels.get(label) else { return Ok(None) };
                if !node.labels.contains(&lid) {
                    return Ok(None);
                }
                let labels: Vec<LabelId> = node.labels.iter().copied().filter(|l| *l != lid).collect();
                let old_ts = std::mem::replace(&mut node.updated_at, *ts);
                self.set_labels(*id, &labels);
                if let Some(set) = self.label_index.get_mut(&lid) {
                    set.remove(*id);
                }
                let props = std::mem::take(&mut self.nodes.get_mut(*id).expect("checked").properties);
                self.unindex_node(lid, *id, &props);
                self.nodes.get_mut(*id).expect("checked").properties = props;
                Ok(Some(Change::AddLabel { id: *id, label: label.clone(), ts: old_ts }))
            }
            Change::CreateIndex { name, label, key } => {
                if self.has_index(label, key) {
                    return Err(MyGraphError::AlreadyExists(format!("index on :{label}({key})")));
                }
                if self.index_by_name(name).is_some() {
                    return Err(MyGraphError::AlreadyExists(format!("index `{name}`")));
                }
                let lid = self.labels.intern(label);
                let mut idx = PropIndex { name: name.clone(), entries: CowMap::default() };
                for nid in self.label_index.get(&lid).into_iter().flat_map(IdBits::iter) {
                    if let Some(v) = self.nodes.get(nid).and_then(|n| n.properties.get(key)) {
                        idx.insert(v, nid);
                    }
                }
                Arc::make_mut(self.prop_index.get_or_default(lid)).insert(key.clone(), idx);
                Ok(Some(Change::DropIndex { label: label.clone(), key: key.clone() }))
            }
            Change::DropIndex { label, key } => {
                if let Some(name) = self.constraint_on(label, key, ConstraintKind::Unique) {
                    return Err(MyGraphError::Execution(format!(
                        "index on :{label}({key}) is used by constraint `{name}`; drop the constraint first"
                    )));
                }
                let removed = self
                    .labels
                    .get(label)
                    .and_then(|l| self.prop_index.get_mut(&l))
                    .and_then(|m| Arc::make_mut(m).remove(key));
                let idx = removed.ok_or_else(|| MyGraphError::NotFound(format!("index on :{label}({key})")))?;
                Ok(Some(Change::CreateIndex { name: idx.name, label: label.clone(), key: key.clone() }))
            }
            Change::CreateConstraint { name, label, key, kind, owns_index } => {
                if self.constraints.contains_key(name) {
                    return Err(MyGraphError::AlreadyExists(format!("constraint `{name}`")));
                }
                if let Some(other) = self.constraint_on(label, key, *kind) {
                    return Err(MyGraphError::AlreadyExists(format!(
                        "constraint `{other}` on :{label}({key}) {}",
                        kind.as_str()
                    )));
                }
                if *kind == ConstraintKind::Unique && !self.has_index(label, key) {
                    return Err(MyGraphError::Execution(format!(
                        "a unique constraint needs an index on :{label}({key})"
                    )));
                }
                let info = ConstraintInfo {
                    name: name.clone(),
                    label: label.clone(),
                    key: key.clone(),
                    kind: *kind,
                    owns_index: *owns_index,
                };
                if let Some(lid) = self.labels.get(label) {
                    for nid in self.label_index.get(&lid).into_iter().flat_map(IdBits::iter) {
                        let value = self.nodes.get(nid).and_then(|n| n.properties.get(key));
                        self.check_node(&info, lid, nid, value)?;
                    }
                }
                Arc::make_mut(&mut self.constraints).insert(name.clone(), info);
                Ok(Some(Change::DropConstraint { name: name.clone() }))
            }
            Change::DropConstraint { name } => {
                let c = Arc::make_mut(&mut self.constraints)
                    .remove(name)
                    .ok_or_else(|| MyGraphError::NotFound(format!("constraint `{name}`")))?;
                Ok(Some(Change::CreateConstraint {
                    name: c.name,
                    label: c.label,
                    key: c.key,
                    kind: c.kind,
                    owns_index: c.owns_index,
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_node(id: NodeId, label: &str) -> Change {
        Change::CreateNode {
            id,
            labels: vec![label.into()],
            properties: PropertyMap::from([("name".into(), Value::from("x"))]),
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn apply_and_inverse_roundtrip() {
        let mut g = Graph::new(0);
        let mut undo = vec![];
        undo.push(g.apply(&create_node(1, "User")).unwrap().unwrap());
        undo.push(g.apply(&create_node(2, "User")).unwrap().unwrap());
        let rel = Change::CreateRelationship {
            id: 7,
            start: 1,
            end: 2,
            rel_type: "KNOWS".into(),
            properties: PropertyMap::new(),
        };
        undo.push(g.apply(&rel).unwrap().unwrap());
        let adj = |other| Adjacent::new(7, other, g.rel_type_id("KNOWS").unwrap());
        assert_eq!(g.node(1).unwrap().outgoing().iter().collect::<Vec<_>>(), [&adj(2)]);
        assert_eq!(g.node(2).unwrap().incoming().iter().collect::<Vec<_>>(), [&adj(1)]);
        assert_eq!(g.relationship_ids_with_type("KNOWS").collect::<Vec<_>>(), vec![7]);
        assert_eq!(g.rel_type_count("KNOWS"), 1);
        assert_eq!(g.node_ids_with_label("User"), vec![1, 2]);
        assert!(g.apply(&Change::DeleteNode { id: 1 }).is_err());

        for c in undo.into_iter().rev() {
            g.apply(&c).unwrap();
        }
        assert_eq!(g.node_count(), 0);
        assert_eq!(g.relationship_count(), 0);
        assert!(g.node_ids_with_label("User").is_empty());
        assert_eq!(g.rel_type_count("KNOWS"), 0);
    }

    #[test]
    fn stored_elements_are_compact_and_ids_have_a_limit() {
        assert_eq!(std::mem::size_of::<Adjacent>(), 16);
        assert_eq!(std::mem::size_of::<Option<Relationship>>(), 32);
        assert_eq!(std::mem::size_of::<Option<Node>>(), 96);
        let a = Adjacent::new(MAX_ID, MAX_ID - (1 << 40), 3);
        assert_eq!((a.rel(), a.other(), a.rel_type), (MAX_ID, MAX_ID - (1 << 40), 3));
        let mut g = Graph::new(0);
        assert!(g.apply(&create_node(MAX_ID + 1, "User")).is_err());
        assert_eq!((g.node_count(), g.label_count("User")), (0, 0));
    }

    #[test]
    fn index_changes_are_invertible() {
        let mut g = Graph::new(0);
        g.apply(&create_node(1, "User")).unwrap();
        let create = Change::CreateIndex { name: "i".into(), label: "User".into(), key: "name".into() };
        let inv = g.apply(&create).unwrap().unwrap();
        assert_eq!(g.nodes_by_property("User", "name", &Value::from("x")), Some(vec![1]));
        assert!(g.apply(&create).is_err(), "duplicate index");
        g.apply(&create_node(2, "User")).unwrap();
        g.apply(&Change::SetNodeProperty { id: 1, key: "name".into(), value: Some(1.0.into()), ts: 2 }).unwrap();
        assert_eq!(g.nodes_by_property("User", "name", &Value::from("x")), Some(vec![2]));
        assert_eq!(g.nodes_by_property("User", "name", &Value::from(1)), Some(vec![1]));
        assert_eq!(g.nodes_by_property("User", "name", &Value::from(vec![1])), None, "lists are not indexed");
        assert_eq!(g.nodes_by_property("User", "name", &Value::Integer(1 << 60)), None, "beyond 2^53: scan");

        let recreate = g.apply(&inv).unwrap().unwrap();
        assert!(!g.has_index("User", "name"));
        assert_eq!(recreate, create);
        g.apply(&recreate).unwrap();
        assert_eq!(g.indexes()[0].entries, 2);
    }

    #[test]
    fn constraint_changes_are_invertible() {
        let mut g = Graph::new(0);
        g.apply(&create_node(1, "User")).unwrap();
        let unique = Change::CreateConstraint {
            name: "u".into(),
            label: "User".into(),
            key: "name".into(),
            kind: ConstraintKind::Unique,
            owns_index: false,
        };
        assert!(g.apply(&unique).is_err(), "a unique constraint needs an index");
        g.apply(&Change::CreateIndex { name: "i".into(), label: "User".into(), key: "name".into() }).unwrap();
        let inv = g.apply(&unique).unwrap().unwrap();
        assert_eq!(inv, Change::DropConstraint { name: "u".into() });
        assert!(g.apply(&Change::DropIndex { label: "User".into(), key: "name".into() }).is_err());

        // Both nodes are named "x".
        let second = create_node(2, "User");
        g.apply(&second).unwrap();
        assert!(matches!(g.check_constraints(&[second]), Err(MyGraphError::ConstraintViolation(_))));
        assert!(g.check_constraints(&[create_node(1, "User")]).is_err(), "node 1 shares its value too");
        g.apply(&Change::DeleteNode { id: 2 }).unwrap();

        let recreate = g.apply(&inv).unwrap().unwrap();
        assert_eq!(recreate, unique);
        assert!(g.constraints().is_empty());
        g.apply(&recreate).unwrap();
        assert_eq!(g.constraint_on("User", "name", ConstraintKind::Unique), Some("u"));

        let not_null = Change::CreateConstraint {
            name: "n".into(),
            label: "User".into(),
            key: "age".into(),
            kind: ConstraintKind::NotNull,
            owns_index: false,
        };
        assert!(matches!(g.apply(&not_null), Err(MyGraphError::ConstraintViolation(_))));
        assert_eq!(g.constraints().len(), 1, "a failed create changes nothing");
    }

    #[test]
    fn lists_labels_types_and_keys() {
        let mut g = Graph::new(0);
        g.apply(&create_node(1, "B")).unwrap();
        g.apply(&create_node(2, "A")).unwrap();
        g.apply(&Change::CreateRelationship {
            id: 1,
            start: 1,
            end: 2,
            rel_type: "R".into(),
            properties: PropertyMap::from([("w".into(), Value::from(1))]),
        })
        .unwrap();
        assert_eq!(g.label_names(), vec!["A", "B"]);
        assert_eq!(g.rel_type_names(), vec!["R"]);
        assert_eq!(g.property_keys(), vec!["name", "w"]);
        g.apply(&Change::DeleteRelationship { id: 1 }).unwrap();
        g.apply(&Change::RemoveLabel { id: 1, label: "B".into(), ts: 2 }).unwrap();
        assert_eq!(g.label_names(), vec!["A"], "labels without nodes are not listed");
        assert!(g.rel_type_names().is_empty());
    }

    #[test]
    fn index_postings_grow_and_shrink() {
        let mut g = Graph::new(0);
        g.apply(&Change::CreateIndex { name: "i".into(), label: "User".into(), key: "name".into() }).unwrap();
        let mut undo = vec![];
        for id in [3, 1, 2] {
            undo.push(g.apply(&create_node(id, "User")).unwrap().unwrap()); // all named "x"
        }
        assert_eq!(g.nodes_by_property("User", "name", &Value::from("x")), Some(vec![1, 2, 3]));
        assert_eq!(g.count_by_property("User", "name", &Value::from("x")), Some(3));
        let set = |id, v: &str| Change::SetNodeProperty { id, key: "name".into(), value: Some(v.into()), ts: 2 };
        undo.push(g.apply(&set(1, "y")).unwrap().unwrap());
        undo.push(g.apply(&set(2, "y")).unwrap().unwrap());
        assert_eq!(g.nodes_by_property("User", "name", &Value::from("x")), Some(vec![3]));
        assert_eq!(g.nodes_by_property("User", "name", &Value::from("y")), Some(vec![1, 2]));
        assert_eq!(g.indexes()[0].entries, 3);
        for c in undo.into_iter().rev() {
            g.apply(&c).unwrap();
        }
        assert_eq!(g.nodes_by_property("User", "name", &Value::from("x")), Some(vec![]));
        assert_eq!(g.indexes()[0].entries, 0);
    }

    #[test]
    fn index_keys_are_ordered_like_cypher_compares() {
        let big = 1i64 << 53;
        let mut values = vec![Value::from(false), Value::from(true)];
        values.extend([f64::NEG_INFINITY, -1.5, -0.0, 0.5, 2.0, 2.5, 1e300, f64::INFINITY].map(Value::from));
        values.extend([i64::MIN, -2, 1, big - 1, big, big + 1, big + 2, i64::MAX - 1, i64::MAX].map(Value::from));
        values.extend([big as f64, i64::MAX as f64].map(Value::from));
        values.extend(["", "a", "ab", "b"].map(Value::from));
        let keys: Vec<IndexKey> = values.iter().map(|v| IndexKey::from_value(v).unwrap()).collect();
        for a in &keys {
            for b in &keys {
                assert_eq!(a.cmp(b), b.cmp(a).reverse(), "{a:?} {b:?}");
                assert_eq!(a.cmp(b).is_eq(), a == b, "{a:?} {b:?}");
                for c in &keys {
                    assert!(!(a <= b && b <= c) || a <= c, "{a:?} {b:?} {c:?}");
                }
            }
        }
    }

    #[test]
    fn set_property_inverse_restores_old_value() {
        let mut g = Graph::new(0);
        g.apply(&create_node(1, "User")).unwrap();
        let set = Change::SetNodeProperty { id: 1, key: "name".into(), value: Some("y".into()), ts: 5 };
        let inv = g.apply(&set).unwrap().unwrap();
        assert_eq!(g.node(1).unwrap().properties.get("name").cloned().unwrap(), Value::from("y"));
        g.apply(&inv).unwrap();
        assert_eq!(g.node(1).unwrap().properties.get("name").cloned().unwrap(), Value::from("x"));
        assert_eq!(g.node(1).unwrap().updated_at, 1);
    }
}
