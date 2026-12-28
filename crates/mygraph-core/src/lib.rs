//! MyGraph core: property-graph model, values, database/schema catalog and the
//! transactional write context used by the query engine.
//!
//! This crate has no knowledge of Cypher, storage formats or networking.

mod adjacency;
pub mod catalog;
pub mod cow_map;
pub mod error;
pub mod graph;
pub mod path_cache;
pub mod props;
pub mod slots;
pub mod strategy;
pub mod transaction;
pub mod value;

pub use adjacency::{Adjacents, AdjacentsIter};
pub use catalog::{Catalog, GraphDatabase, IdAllocator, Op, Schema, DEFAULT_DATABASE, DEFAULT_SCHEMA};
pub use error::{MyGraphError, Result};
pub use graph::{
    Adjacent, Change, ConstraintInfo, ConstraintKind, Graph, IdHasher, IdMap, IdSet, IndexInfo, IndexKey, LabelId,
    Node, NodeId, RelId, RelTypeId, Relationship, SchemaId, ValueRange, MAX_ID,
};
pub use path_cache::{CachedPaths, PathCache, PathKey, DEFAULT_PATH_CACHE_ENTRIES};
pub use props::{KeyInterner, Properties};
pub use strategy::{Helpers, StrategyState, Tier, Tuning};
pub use transaction::{now_millis, Journal, WriteContext};
pub use value::{format_identifier, NodeValue, PathValue, PropertyMap, RelationshipValue, Value, MAX_VALUE_NESTING};
