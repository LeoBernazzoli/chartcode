pub mod accuracy;
pub mod bootstrap;
pub mod chunker;
pub mod claude_parser;
pub mod config;
pub mod context;
pub mod file_context;
pub mod graph;
pub mod hook;
pub mod impact;
pub mod model;
pub mod monitor;
pub mod pagerank;
pub mod patterns;
pub mod prompt;
#[cfg(feature = "python")]
pub mod python;
pub mod quick_index;
pub mod reconcile;
pub mod relevant;
pub mod resolver;
pub mod snapshot;
pub mod storage;
pub mod sync_rules;
pub mod tick;
pub mod tier;
pub mod treesitter;

// Re-export main types for convenience
pub use chunker::{Chunk, chunk_text};
pub use graph::{ExploreResult, ExtractionResult, IngestReport, KnowledgeGraph, PathResult};
pub use model::{Edge, Evidence, Node, NodeId, Ontology, Source};
pub use prompt::PromptTask;
pub use storage::{load, load_or_create, save};
