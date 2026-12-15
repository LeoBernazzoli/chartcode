use crate::model::*;
use crate::resolver::EntityResolver;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use thiserror::Error;

#[derive(Error, Debug)]
pub enum GraphError {
    #[error("node not found: {0}")]
    NodeNotFound(String),
    #[error("invalid node type '{0}': not in ontology")]
    InvalidNodeType(String),
    #[error("invalid edge type '{0}': not in ontology")]
    InvalidEdgeType(String),
    #[error("duplicate node name: {0}")]
    DuplicateNode(String),
}

/// Result of navigating from a node.
#[derive(Debug, Clone, Serialize)]
pub struct Neighbor {
    pub node: Node,
    pub relation_type: String,
    pub direction: Direction,
    pub confidence: f32,
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Direction {
    Outgoing,
    Incoming,
}

/// Result of exploring a topic.
#[derive(Debug, Clone, Serialize)]
pub struct ExploreResult {
    pub entity: Node,
    pub relations: Vec<Neighbor>,
    pub evidence: Vec<Evidence>,
    pub related_topics: Vec<String>,
}

/// Result of ingesting extracted data.
#[derive(Debug, Clone, Serialize)]
pub struct IngestReport {
    pub added: usize,
    pub merged: usize,
    pub rejected: usize,
    pub edges_added: usize,
    pub edges_deduped: usize,
    pub errors: Vec<String>,
}

/// Path between two entities.
#[derive(Debug, Clone, Serialize)]
pub struct PathResult {
    pub found: bool,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub length: usize,
}

/// Graph quality metrics.
#[derive(Debug, Clone, Serialize)]
pub struct QualityMetrics {
    pub total_nodes: usize,
    pub total_edges: usize,
    pub orphan_count: usize,
    pub orphan_ratio: f64,
    pub related_to_ratio: f64,
    pub avg_degree: f64,
    pub documents: usize,
}

/// Graph statistics.
#[derive(Debug, Clone, Serialize)]
pub struct GraphStats {
    pub node_count: usize,
    pub edge_count: usize,
    pub document_count: usize,
    pub memory_count: usize,
    pub node_types: HashMap<String, usize>,
    pub edge_types: HashMap<String, usize>,
}

// ── The Knowledge Graph ─────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeGraph {
    pub(crate) nodes: HashMap<NodeId, Node>,
    pub(crate) edges: Vec<Edge>,
    /// Adjacency: node_id -> list of edge indices
    pub(crate) adjacency: HashMap<NodeId, Vec<usize>>,
    pub ontology: Ontology,
    /// Name index: normalized_name -> list of node IDs
    pub(crate) index_by_name: HashMap<String, Vec<NodeId>>,
    /// Type index: type_name -> list of node IDs
    pub(crate) index_by_type: HashMap<String, Vec<NodeId>>,
    pub(crate) next_node_id: u64,
    pub(crate) next_edge_id: u64,
    pub(crate) documents: Vec<String>,
}

impl KnowledgeGraph {
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            edges: Vec::new(),
            adjacency: HashMap::new(),
            ontology: Ontology::default(),
            index_by_name: HashMap::new(),
            index_by_type: HashMap::new(),
            next_node_id: 1,
            next_edge_id: 1,
            documents: Vec::new(),
        }
    }

    // ── Node Operations ─────────────────────────────────────────

    /// Insert a node into the graph. Returns the node ID.
    pub fn add_node(&mut self, mut node: Node) -> Result<NodeId, GraphError> {
        if !self.ontology.is_valid_node_type(&node.node_type) {
            return Err(GraphError::InvalidNodeType(node.node_type.clone()));
        }

        node.id = self.next_node_id;
        self.next_node_id += 1;
        let id = node.id;
        self.index_node(&node);
        self.nodes.insert(id, node);
        Ok(id)
    }

    /// Add a node to the name (and alias) and type indexes.
    fn index_node(&mut self, node: &Node) {
        self.index_by_name
            .entry(node.normalized_name())
            .or_default()
            .push(node.id);
        for alias in &node.aliases {
            let norm_alias = alias.trim().to_lowercase();
            if !norm_alias.is_empty() {
                self.index_by_name
                    .entry(norm_alias)
                    .or_default()
                    .push(node.id);
            }
        }
        self.index_by_type
            .entry(node.node_type.clone())
            .or_default()
            .push(node.id);
    }

    /// Rebuild every index from `nodes` and `edges`. Nodes are indexed in
    /// id order, so [`KnowledgeGraph::lookup`] keeps preferring older nodes.
    fn rebuild_indexes(&mut self) {
        self.index_by_name.clear();
        self.index_by_type.clear();
        let nodes = std::mem::take(&mut self.nodes);
        let mut ids: Vec<NodeId> = nodes.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            self.index_node(&nodes[&id]);
        }
        self.nodes = nodes;
        self.rebuild_adjacency();
    }

    /// Lookup a node by name (exact or alias match, case-insensitive).
    /// Falls back to substring and fuzzy matching if exact match fails.
    pub fn lookup(&self, name: &str) -> Option<&Node> {
        let norm = name.trim().to_lowercase();

        // 1. Exact match on name or alias
        if let Some(ids) = self.index_by_name.get(&norm)
            && let Some(id) = ids.first()
        {
            return self.nodes.get(id);
        }

        // 2. Try common variants: singular/plural
        let variants = [if norm.ends_with('s') {
            norm[..norm.len() - 1].to_string()
        } else {
            format!("{}s", norm)
        }];
        for variant in &variants {
            if let Some(ids) = self.index_by_name.get(variant.as_str())
                && let Some(id) = ids.first()
            {
                return self.nodes.get(id);
            }
        }

        // 3. Substring match: only if the search term is long enough (>=6 chars)
        //    and the match is significant (not just matching "C" inside "Claude").
        //    The oldest match wins, as above: the first one in `nodes`, a hash
        //    map, would change from one process to the next.
        if norm.len() >= 6 {
            return self
                .nodes
                .values()
                .filter(|node| {
                    let node_norm = node.normalized_name();
                    // Search term contained in node name (e.g., "cell division" in "Cell Division Process")
                    node_norm.contains(&norm)
                        // Node name contained in search term, only if node name is >=6 chars
                        // (avoids "C" matching "Claude Code")
                        || (node_norm.len() >= 6 && norm.contains(&node_norm))
                })
                .min_by_key(|node| node.id);
        }

        None
    }

    /// Get a node by ID.
    pub fn get_node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(&id)
    }

    pub fn get_node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        self.nodes.get_mut(&id)
    }

    /// Iterate over all nodes.
    pub fn all_nodes(&self) -> impl Iterator<Item = &Node> {
        self.nodes.values()
    }

    /// Get next available node ID.
    pub fn next_node_id(&self) -> u64 {
        self.next_node_id
    }

    /// Remove a node and its associated edges.
    pub fn remove_node(&mut self, id: NodeId) {
        if let Some(node) = self.nodes.remove(&id) {
            self.unindex_node(&node);
            // Remove edges referencing this node
            let old_len = self.edges.len();
            self.edges.retain(|e| e.from != id && e.to != id);
            if self.edges.len() != old_len {
                self.rebuild_adjacency();
            }
            // Remove from adjacency
            self.adjacency.remove(&id);
        }
    }

    /// Remove a removed node from the name (and alias) and type indexes.
    fn unindex_node(&mut self, node: &Node) {
        let aliases = node.aliases.iter().map(|alias| alias.trim().to_lowercase());
        for name in std::iter::once(node.normalized_name()).chain(aliases) {
            if let Some(ids) = self.index_by_name.get_mut(&name) {
                ids.retain(|&id| id != node.id);
            }
        }
        if let Some(ids) = self.index_by_type.get_mut(&node.node_type) {
            ids.retain(|&id| id != node.id);
        }
    }

    /// Rebuild adjacency index from edges.
    fn rebuild_adjacency(&mut self) {
        self.adjacency.clear();
        for (idx, edge) in self.edges.iter().enumerate() {
            self.adjacency.entry(edge.from).or_default().push(idx);
            self.adjacency.entry(edge.to).or_default().push(idx);
        }
    }

    /// Replace everything extracted from source code with what `index` adds.
    ///
    /// Code nodes and code-analysis edges are removed before `index` runs;
    /// recorded facts (decisions, errors, ...) stay. Their edges to code
    /// entities are re-attached to the new entity with the same name, type
    /// and file, and dropped if there is none. Indexing a project twice
    /// therefore gives the same graph instead of a duplicate of it.
    pub fn replace_code_analysis<T>(&mut self, index: impl FnOnce(&mut Self) -> T) -> T {
        type CodeKey = (String, String, String);
        fn code_key(node: &Node) -> Option<CodeKey> {
            match &node.source {
                Source::CodeAnalysis { file } => {
                    Some((node.name.clone(), node.node_type.clone(), file.clone()))
                }
                _ => None,
            }
        }
        let is_code = |source: &Source| matches!(source, Source::CodeAnalysis { .. });

        // Edges between facts and code entities, with the code endpoints
        // identified by key rather than by id.
        let mut links: Vec<(Edge, Option<CodeKey>, Option<CodeKey>)> = Vec::new();
        for edge in self.edges.iter().filter(|e| !is_code(&e.source)) {
            let from_key = self.nodes.get(&edge.from).and_then(code_key);
            let to_key = self.nodes.get(&edge.to).and_then(code_key);
            if from_key.is_some() || to_key.is_some() {
                links.push((edge.clone(), from_key, to_key));
            }
        }

        self.nodes.retain(|_, node| !is_code(&node.source));
        let nodes = &self.nodes;
        self.edges.retain(|e| {
            !is_code(&e.source) && nodes.contains_key(&e.from) && nodes.contains_key(&e.to)
        });
        self.rebuild_indexes();

        let result = index(self);

        // Several entities can share a key (overloads): link the oldest.
        let mut new_ids: HashMap<CodeKey, NodeId> = HashMap::new();
        for node in self.nodes.values() {
            if let Some(key) = code_key(node) {
                new_ids
                    .entry(key)
                    .and_modify(|id| *id = (*id).min(node.id))
                    .or_insert(node.id);
            }
        }
        for (mut edge, from_key, to_key) in links {
            let resolve = |id: NodeId, key: Option<CodeKey>| match key {
                Some(key) => new_ids.get(&key).copied(),
                None => Some(id),
            };
            if let (Some(from), Some(to)) = (resolve(edge.from, from_key), resolve(edge.to, to_key))
            {
                edge.from = from;
                edge.to = to;
                let _ = self.add_edge(edge);
            }
        }
        result
    }

    /// Replace the code nodes extracted from `file` with `nodes`, keeping
    /// the ones that are still there. [`crate::bootstrap::reindex_file`]
    /// uses this to index a file again after an edit.
    ///
    /// Old and new nodes are matched by name and type, in order. A matched
    /// node keeps its id and its edges, so references to it from other
    /// files and links from recorded facts stay; it takes the new
    /// definition text. Old nodes left unmatched are removed with their
    /// edges. The file's own reference edges (code-analysis edges recorded
    /// for `file`) are removed too, for the caller to add again.
    ///
    /// Returns the id of each of `nodes`, or `None` for one the ontology
    /// rejects.
    pub fn replace_file_nodes(&mut self, file: &str, nodes: Vec<Node>) -> Vec<Option<NodeId>> {
        let from_file =
            |source: &Source| matches!(source, Source::CodeAnalysis { file: f } if f == file);

        // Oldest first, so that the first of several same-named nodes, the
        // one recorded facts are linked to, stays the first.
        let mut old_ids: Vec<NodeId> = self
            .nodes
            .values()
            .filter(|node| from_file(&node.source))
            .map(|node| node.id)
            .collect();
        old_ids.sort_unstable();
        let mut old: HashMap<(String, String), VecDeque<NodeId>> = HashMap::new();
        for id in old_ids {
            let node = &self.nodes[&id];
            old.entry((node.name.clone(), node.node_type.clone()))
                .or_default()
                .push_back(id);
        }

        let ids = nodes
            .into_iter()
            .map(|node| {
                let key = (node.name.clone(), node.node_type.clone());
                match old.get_mut(&key).and_then(VecDeque::pop_front) {
                    Some(id) => {
                        if let Some(kept) = self.nodes.get_mut(&id) {
                            kept.definition = node.definition;
                        }
                        Some(id)
                    }
                    None => self.add_node(node).ok(),
                }
            })
            .collect();

        let removed: HashSet<NodeId> = old.into_values().flatten().collect();
        for id in &removed {
            if let Some(node) = self.nodes.remove(id) {
                self.unindex_node(&node);
            }
        }
        let edge_count = self.edges.len();
        self.edges.retain(|edge| {
            !removed.contains(&edge.from) && !removed.contains(&edge.to) && !from_file(&edge.source)
        });
        if self.edges.len() != edge_count {
            self.rebuild_adjacency();
        }
        ids
    }

    /// Replace the Rust definitions and outgoing reference edges of one
    /// file, resolving references by name against the whole graph.
    ///
    /// Unlike [`crate::bootstrap::reindex_file`], which `chartcode reindex`
    /// uses, it handles only Rust and has no import-aware resolution; it is
    /// handy for building small graphs.
    pub fn reindex_file_with_references(&mut self, file_path: &str, source_code: &str) {
        self.remove_file_entities(file_path);
        self.edges
            .retain(|e| !matches!(&e.source, Source::CodeAnalysis { file } if file == file_path));
        self.rebuild_adjacency();

        let (entities, references) =
            crate::treesitter::parse_rust_code_with_references(source_code, file_path);
        self.add_code_entities(file_path, entities);

        // The file itself is the source of every reference edge.
        let file_node_id = if let Some(n) = self.lookup(file_path) {
            n.id
        } else {
            let mut file_node = Node::new(
                0,
                file_path.to_string(),
                "File".to_string(),
                format!("Source file {}", file_path),
                1.0,
                Source::CodeAnalysis {
                    file: file_path.to_string(),
                },
            );
            file_node.tier = crate::tier::ImportanceTier::Minor;
            self.add_node(file_node).unwrap_or(0)
        };

        for reference in references {
            // Exact lookup first, then a field such as `User.password_hash`
            // referenced by its short name: the oldest such field.
            let target = self
                .lookup(&reference.target_name)
                .map(|n| n.id)
                .or_else(|| {
                    let suffix = format!(".{}", reference.target_name);
                    self.all_nodes()
                        .filter(|n| n.name.ends_with(&suffix))
                        .map(|n| n.id)
                        .min()
                });
            if let Some(target_id) = target
                && file_node_id != 0
                && file_node_id != target_id
            {
                let edge = Edge::new(
                    0,
                    file_node_id,
                    target_id,
                    reference.ref_type.relation_type().to_string(),
                    1.0,
                    Source::CodeAnalysis {
                        file: file_path.to_string(),
                    },
                );
                let _ = self.add_edge(edge);
            }
        }
    }

    /// Remove every node extracted from `file_path`, with its edges.
    fn remove_file_entities(&mut self, file_path: &str) {
        let to_remove: Vec<NodeId> = self
            .all_nodes()
            .filter(|n| matches!(&n.source, Source::CodeAnalysis { file } if file == file_path))
            .map(|n| n.id)
            .collect();
        for id in to_remove {
            self.remove_node(id);
        }
    }

    /// Add parsed definitions of `file_path` as code nodes.
    fn add_code_entities(&mut self, file_path: &str, entities: Vec<crate::treesitter::CodeEntity>) {
        for entity in entities {
            let mut node = Node::new(
                0,
                entity.name,
                entity.entity_type,
                entity.definition,
                1.0,
                Source::CodeAnalysis {
                    file: file_path.to_string(),
                },
            );
            node.tier = crate::tier::ImportanceTier::Minor;
            let _ = self.add_node(node);
        }
    }

    /// References extracted from source code that point at node `id`: one
    /// per inbound code-analysis edge, in the order the edges were added.
    pub fn references_to(&self, id: NodeId) -> Vec<crate::treesitter::CodeReference> {
        let Some(target) = self.nodes.get(&id) else {
            return Vec::new();
        };
        self.inbound_edges(id)
            .filter_map(|edge| match &edge.source {
                Source::CodeAnalysis { file } => Some(crate::treesitter::CodeReference {
                    source_file: file.clone(),
                    source_line: 0, // edges do not record line numbers
                    target_name: target.name.clone(),
                    ref_type: crate::treesitter::RefType::from_relation_type(&edge.relation_type),
                    receiver_classes: Vec::new(),
                }),
                _ => None,
            })
            .collect()
    }

    /// Number of edges from other nodes that point at node `id`, whatever
    /// their source.
    pub fn inbound_reference_count(&self, id: NodeId) -> usize {
        self.inbound_edges(id).count()
    }

    /// Edges from other nodes that point at node `id`.
    fn inbound_edges(&self, id: NodeId) -> impl Iterator<Item = &Edge> {
        self.adjacency
            .get(&id)
            .into_iter()
            .flatten()
            .filter_map(|&idx| self.edges.get(idx))
            .filter(move |edge| edge.to == id && edge.from != id)
    }

    /// Get all nodes of a given type.
    pub fn nodes_by_type(&self, type_name: &str) -> Vec<&Node> {
        self.index_by_type
            .get(type_name)
            .map(|ids| ids.iter().filter_map(|id| self.nodes.get(id)).collect())
            .unwrap_or_default()
    }

    // ── Edge Operations ─────────────────────────────────────────

    /// Add an edge between two nodes. Deduplicates: if an edge with the
    /// same (from, to, relation_type) already exists, keeps the one with
    /// higher confidence and merges evidence.
    pub fn add_edge(&mut self, mut edge: Edge) -> Result<u64, GraphError> {
        if !self.nodes.contains_key(&edge.from) {
            return Err(GraphError::NodeNotFound(format!("node id {}", edge.from)));
        }
        if !self.nodes.contains_key(&edge.to) {
            return Err(GraphError::NodeNotFound(format!("node id {}", edge.to)));
        }
        if !self.ontology.is_valid_edge_type(&edge.relation_type) {
            return Err(GraphError::InvalidEdgeType(edge.relation_type.clone()));
        }

        // Self-loop check
        if edge.from == edge.to {
            return Err(GraphError::NodeNotFound("self-loop not allowed".into()));
        }

        // Duplicate check: same (from, to, relation_type)
        let rel_norm = edge.relation_type.to_lowercase();
        for existing in &mut self.edges {
            if existing.from == edge.from
                && existing.to == edge.to
                && existing.relation_type.to_lowercase() == rel_norm
            {
                // Merge: keep higher confidence, merge evidence
                if edge.confidence > existing.confidence {
                    existing.confidence = edge.confidence;
                }
                for ev in &edge.evidence {
                    let already = existing
                        .evidence
                        .iter()
                        .any(|e| e.text_snippet == ev.text_snippet);
                    if !already {
                        existing.evidence.push(ev.clone());
                    }
                }
                return Ok(existing.id);
            }
        }

        edge.id = self.next_edge_id;
        self.next_edge_id += 1;
        let id = edge.id;
        let idx = self.edges.len();

        self.adjacency.entry(edge.from).or_default().push(idx);
        self.adjacency.entry(edge.to).or_default().push(idx);

        self.edges.push(edge);
        Ok(id)
    }

    // ── Navigation ──────────────────────────────────────────────

    /// Get all neighbors of a node (both directions).
    pub fn neighbors(&self, node_id: NodeId) -> Vec<Neighbor> {
        let edge_indices = match self.adjacency.get(&node_id) {
            Some(indices) => indices,
            None => return Vec::new(),
        };

        edge_indices
            .iter()
            .filter_map(|&idx| {
                let edge = self.edges.get(idx)?;
                let (other_id, direction) = if edge.from == node_id {
                    (edge.to, Direction::Outgoing)
                } else {
                    (edge.from, Direction::Incoming)
                };
                let other_node = self.nodes.get(&other_id)?;
                Some(Neighbor {
                    node: other_node.clone(),
                    relation_type: edge.relation_type.clone(),
                    direction,
                    confidence: edge.confidence,
                    evidence: edge.evidence.clone(),
                })
            })
            .collect()
    }

    /// Get neighbors filtered by type.
    pub fn neighbors_by_type(&self, node_id: NodeId, type_filter: &str) -> Vec<Neighbor> {
        self.neighbors(node_id)
            .into_iter()
            .filter(|n| n.node.node_type.to_lowercase() == type_filter.to_lowercase())
            .collect()
    }

    /// Follow a specific relation type from a node.
    pub fn follow(&self, node_id: NodeId, relation_type: &str) -> Vec<Neighbor> {
        self.neighbors(node_id)
            .into_iter()
            .filter(|n| {
                n.relation_type.to_lowercase() == relation_type.to_lowercase()
                    && n.direction == Direction::Outgoing
            })
            .collect()
    }

    /// Find shortest path between two nodes (BFS).
    pub fn path(&self, from_name: &str, to_name: &str) -> PathResult {
        let from_node = match self.lookup(from_name) {
            Some(n) => n,
            None => {
                return PathResult {
                    found: false,
                    nodes: Vec::new(),
                    edges: Vec::new(),
                    length: 0,
                };
            }
        };
        let to_node = match self.lookup(to_name) {
            Some(n) => n,
            None => {
                return PathResult {
                    found: false,
                    nodes: Vec::new(),
                    edges: Vec::new(),
                    length: 0,
                };
            }
        };

        let from_id = from_node.id;
        let to_id = to_node.id;

        if from_id == to_id {
            return PathResult {
                found: true,
                nodes: vec![from_node.clone()],
                edges: Vec::new(),
                length: 0,
            };
        }

        // BFS
        let mut visited: HashMap<NodeId, (NodeId, usize)> = HashMap::new(); // node -> (parent, edge_idx)
        let mut queue: std::collections::VecDeque<NodeId> = std::collections::VecDeque::new();
        visited.insert(from_id, (from_id, usize::MAX));
        queue.push_back(from_id);

        while let Some(current) = queue.pop_front() {
            if current == to_id {
                break;
            }
            if let Some(edge_indices) = self.adjacency.get(&current) {
                for &idx in edge_indices {
                    if let Some(edge) = self.edges.get(idx) {
                        let next = if edge.from == current {
                            edge.to
                        } else {
                            edge.from
                        };
                        if let std::collections::hash_map::Entry::Vacant(e) = visited.entry(next) {
                            e.insert((current, idx));
                            queue.push_back(next);
                        }
                    }
                }
            }
        }

        if !visited.contains_key(&to_id) {
            return PathResult {
                found: false,
                nodes: Vec::new(),
                edges: Vec::new(),
                length: 0,
            };
        }

        // Reconstruct path
        let mut path_nodes: Vec<Node> = Vec::new();
        let mut path_edges: Vec<Edge> = Vec::new();
        let mut current = to_id;
        while current != from_id {
            path_nodes.push(self.nodes[&current].clone());
            let (parent, edge_idx) = visited[&current];
            if edge_idx != usize::MAX {
                path_edges.push(self.edges[edge_idx].clone());
            }
            current = parent;
        }
        path_nodes.push(self.nodes[&from_id].clone());
        path_nodes.reverse();
        path_edges.reverse();
        let length = path_edges.len();

        PathResult {
            found: true,
            nodes: path_nodes,
            edges: path_edges,
            length,
        }
    }

    /// Explore a topic: get entity + all connections + evidence.
    pub fn explore(&self, name: &str) -> Option<ExploreResult> {
        let node = self.lookup(name)?;
        let relations = self.neighbors(node.id);
        let evidence = node.evidence.clone();
        let related_topics: Vec<String> = relations.iter().map(|n| n.node.name.clone()).collect();

        Some(ExploreResult {
            entity: node.clone(),
            relations,
            evidence,
            related_topics,
        })
    }

    // ── Ingestion ───────────────────────────────────────────────

    /// Resolve an entity name: try exact map, then graph lookup, then fuzzy.
    fn resolve_entity_name(
        &self,
        name: &str,
        name_to_id: &HashMap<String, NodeId>,
    ) -> Option<NodeId> {
        // 1. Exact match in current extraction batch
        if let Some(id) = name_to_id.get(name) {
            return Some(*id);
        }
        // 2. Lookup by name/alias in graph
        if let Some(node) = self.lookup(name) {
            return Some(node.id);
        }
        // 3. Fuzzy match against all nodes
        let resolver = EntityResolver::new(0.85);
        let existing: Vec<&Node> = self.nodes.values().collect();
        resolver.resolve(name, &existing)
    }

    /// Ingest extracted entities and relations from an agent.
    /// Handles entity resolution, dedup, and validation.
    pub fn ingest(&mut self, extraction: &ExtractionResult) -> IngestReport {
        let resolver = EntityResolver::new(0.85);
        let mut report = IngestReport {
            added: 0,
            merged: 0,
            rejected: 0,
            edges_added: 0,
            edges_deduped: 0,
            errors: Vec::new(),
        };

        // Reject entities with empty names
        let valid_entities: Vec<&ExtractedEntity> = extraction
            .entities
            .iter()
            .filter(|e| !e.name.trim().is_empty())
            .collect();

        // Map from extraction name -> resolved node ID
        let mut name_to_id: HashMap<String, NodeId> = HashMap::new();

        // Process entities
        for entity in &valid_entities {
            let existing_nodes: Vec<&Node> = self.nodes.values().collect();

            match resolver.resolve(&entity.name, &existing_nodes) {
                Some(existing_id) => {
                    // Merge: keep definition with higher confidence, add aliases
                    if let Some(node) = self.nodes.get_mut(&existing_id) {
                        // Pick definition: prefer higher confidence, then longer
                        if entity.confidence > node.confidence
                            || (entity.confidence == node.confidence
                                && entity.definition.len() > node.definition.len())
                        {
                            node.definition = entity.definition.clone();
                        }
                        // Update confidence to max
                        if entity.confidence > node.confidence {
                            node.confidence = entity.confidence;
                        }
                        for alias in &entity.aliases {
                            let norm = alias.trim().to_lowercase();
                            if !norm.is_empty() && !node.all_names_normalized().contains(&norm) {
                                node.aliases.push(alias.clone());
                                self.index_by_name
                                    .entry(norm)
                                    .or_default()
                                    .push(existing_id);
                            }
                        }
                        node.evidence.extend(entity.evidence.clone());
                    }
                    name_to_id.insert(entity.name.clone(), existing_id);
                    report.merged += 1;
                }
                None => {
                    // New entity
                    let mut new_node = Node::new(
                        0, // will be assigned in add_node
                        entity.name.clone(),
                        entity.entity_type.clone(),
                        entity.definition.clone(),
                        entity.confidence,
                        entity.source.clone(),
                    );
                    new_node.aliases = entity.aliases.clone();
                    new_node.evidence = entity.evidence.clone();

                    match self.add_node(new_node) {
                        Ok(id) => {
                            name_to_id.insert(entity.name.clone(), id);
                            report.added += 1;
                        }
                        Err(e) => {
                            report
                                .errors
                                .push(format!("entity '{}': {}", entity.name, e));
                            report.rejected += 1;
                        }
                    }
                }
            }
        }

        // Process relations
        for relation in &extraction.relations {
            // Skip self-referencing relations by name
            if relation.source.trim().to_lowercase() == relation.target.trim().to_lowercase() {
                report.edges_deduped += 1;
                continue;
            }

            let from_id = match self.resolve_entity_name(&relation.source, &name_to_id) {
                Some(id) => id,
                None => {
                    report
                        .errors
                        .push(format!("relation source '{}' not found", relation.source));
                    continue;
                }
            };
            let to_id = match self.resolve_entity_name(&relation.target, &name_to_id) {
                Some(id) => id,
                None => {
                    report
                        .errors
                        .push(format!("relation target '{}' not found", relation.target));
                    continue;
                }
            };

            let mut edge = Edge::new(
                0,
                from_id,
                to_id,
                relation.relation_type.clone(),
                relation.confidence,
                relation.source_ref.clone(),
            );
            edge.evidence = relation.evidence.clone();

            let edges_before = self.edges.len();
            match self.add_edge(edge) {
                Ok(_) => {
                    if self.edges.len() > edges_before {
                        report.edges_added += 1;
                    } else {
                        report.edges_deduped += 1;
                    }
                }
                Err(e) => {
                    report.errors.push(format!(
                        "edge '{}'->'{}': {}",
                        relation.source, relation.target, e
                    ));
                }
            }
        }

        report
    }

    // ── Graph Maintenance ────────────────────────────────────────

    /// Connect orphan nodes bidirectionally:
    /// 1. Scan orphan definitions for mentions of other entities
    /// 2. Scan other entities' definitions for mentions of orphan names
    ///
    /// Creates "mentions" edges. Returns the number of new connections.
    pub fn connect_orphans(&mut self) -> usize {
        let mut connected: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        for edge in &self.edges {
            connected.insert(edge.from);
            connected.insert(edge.to);
        }
        let orphan_ids: Vec<NodeId> = self
            .nodes
            .keys()
            .filter(|id| !connected.contains(id))
            .copied()
            .collect();

        if orphan_ids.is_empty() {
            return 0;
        }

        // Collect all node info
        let all_nodes: Vec<(NodeId, String, String)> = self
            .nodes
            .iter()
            .map(|(id, n)| (*id, n.name.to_lowercase(), n.definition.to_lowercase()))
            .collect();

        let mut new_edges: Vec<(NodeId, NodeId)> = Vec::new();

        for &orphan_id in &orphan_ids {
            let orphan = match self.nodes.get(&orphan_id) {
                Some(n) => n,
                None => continue,
            };
            let orphan_name_lower = orphan.name.to_lowercase();
            let orphan_def_lower = orphan.definition.to_lowercase();

            for (other_id, other_name, other_def) in &all_nodes {
                if *other_id == orphan_id {
                    continue;
                }

                // Direction 1: orphan definition mentions other entity
                if other_name.len() >= 4
                    && !orphan_def_lower.is_empty()
                    && orphan_def_lower.contains(other_name.as_str())
                {
                    new_edges.push((orphan_id, *other_id));
                    continue; // one connection per pair is enough
                }

                // Direction 2: other entity's definition mentions orphan name
                if orphan_name_lower.len() >= 4
                    && !other_def.is_empty()
                    && other_def.contains(orphan_name_lower.as_str())
                {
                    new_edges.push((*other_id, orphan_id));
                }
            }
        }

        let mut count = 0;
        for (from, to) in new_edges {
            let source = self
                .nodes
                .get(&from)
                .map(|n| n.source.clone())
                .unwrap_or(Source::Inferred);
            let edge = Edge::new(0, from, to, "mentions".to_string(), 0.5, source);
            if self.add_edge(edge).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Discover implicit connections by scanning ALL node definitions
    /// for mentions of other entities. Creates "mentions" edges with
    /// confidence 0.5. Only creates edges that don't already exist.
    /// Returns the number of new connections.
    pub fn discover_connections(&mut self) -> usize {
        // Collect all entity names with their IDs (min 4 chars to avoid noise)
        let name_entries: Vec<(String, NodeId)> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.name.len() >= 4)
            .map(|(id, n)| (n.name.to_lowercase(), *id))
            .collect();

        let mut new_edges: Vec<(NodeId, NodeId)> = Vec::new();

        for (node_id, node) in &self.nodes {
            let def_lower = node.definition.to_lowercase();
            if def_lower.len() < 10 {
                continue;
            }

            for (name_lower, target_id) in &name_entries {
                if target_id == node_id {
                    continue;
                }
                // Check if name appears as a whole word in the definition
                if def_lower.contains(name_lower.as_str()) {
                    // Verify it's not already connected
                    let already = self.edges.iter().any(|e| {
                        (e.from == *node_id && e.to == *target_id)
                            || (e.from == *target_id && e.to == *node_id)
                    });
                    if !already {
                        new_edges.push((*node_id, *target_id));
                    }
                }
            }
        }

        let mut count = 0;
        for (from, to) in new_edges {
            let source = self
                .nodes
                .get(&from)
                .map(|n| n.source.clone())
                .unwrap_or(Source::Inferred);
            let edge = Edge::new(0, from, to, "mentions".to_string(), 0.5, source);
            if self.add_edge(edge).is_ok() {
                count += 1;
            }
        }
        count
    }

    /// Get graph quality metrics.
    pub fn quality_metrics(&self) -> QualityMetrics {
        let total_nodes = self.nodes.len();
        let mut connected: std::collections::HashSet<NodeId> = std::collections::HashSet::new();
        for edge in &self.edges {
            connected.insert(edge.from);
            connected.insert(edge.to);
        }
        let orphan_count = total_nodes - connected.len();

        let related_to_count = self
            .edges
            .iter()
            .filter(|e| e.relation_type.to_lowercase() == "related_to")
            .count();
        let total_edges = self.edges.len();

        let avg_degree = if total_nodes > 0 {
            (total_edges as f64 * 2.0) / total_nodes as f64
        } else {
            0.0
        };

        QualityMetrics {
            total_nodes,
            total_edges,
            orphan_count,
            orphan_ratio: if total_nodes > 0 {
                orphan_count as f64 / total_nodes as f64
            } else {
                0.0
            },
            related_to_ratio: if total_edges > 0 {
                related_to_count as f64 / total_edges as f64
            } else {
                0.0
            },
            avg_degree,
            documents: self.documents.len(),
        }
    }

    // ── Stats ───────────────────────────────────────────────────

    pub fn stats(&self) -> GraphStats {
        let mut node_types: HashMap<String, usize> = HashMap::new();
        for node in self.nodes.values() {
            *node_types.entry(node.node_type.clone()).or_default() += 1;
        }

        let mut edge_types: HashMap<String, usize> = HashMap::new();
        for edge in &self.edges {
            *edge_types.entry(edge.relation_type.clone()).or_default() += 1;
        }

        let memory_count = self
            .nodes
            .values()
            .filter(|n| matches!(n.source, Source::Memory))
            .count();

        GraphStats {
            node_count: self.nodes.len(),
            edge_count: self.edges.len(),
            document_count: self.documents.len(),
            memory_count,
            node_types,
            edge_types,
        }
    }

    /// Get the most recently added nodes.
    pub fn recent(&self, limit: usize) -> Vec<&Node> {
        let mut nodes: Vec<&Node> = self.nodes.values().collect();
        nodes.sort_by_key(|n| std::cmp::Reverse(n.created_at));
        nodes.truncate(limit);
        nodes
    }

    /// Get main topics: node types with their top entities.
    pub fn topics(&self) -> HashMap<String, Vec<String>> {
        let mut topics: HashMap<String, Vec<String>> = HashMap::new();
        for node in self.nodes.values() {
            topics
                .entry(node.node_type.clone())
                .or_default()
                .push(node.name.clone());
        }
        topics
    }

    /// Register a document as indexed.
    pub fn add_document(&mut self, name: &str) {
        if !self.documents.contains(&name.to_string()) {
            self.documents.push(name.to_string());
        }
    }
}

impl Default for KnowledgeGraph {
    fn default() -> Self {
        Self::new()
    }
}

// ── Extraction Result (from agent) ──────────────────────────────

/// What the agent returns after processing an extraction prompt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedEntity {
    pub name: String,
    pub entity_type: String,
    pub definition: String,
    pub aliases: Vec<String>,
    pub confidence: f32,
    pub source: Source,
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedRelation {
    pub source: String,
    pub target: String,
    pub relation_type: String,
    pub confidence: f32,
    pub source_ref: Source,
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionResult {
    pub entities: Vec<ExtractedEntity>,
    pub relations: Vec<ExtractedRelation>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_graph() -> KnowledgeGraph {
        let mut kg = KnowledgeGraph::new();

        let n1 = Node::new(
            0,
            "Marco Bianchi".into(),
            "person".into(),
            "Project manager".into(),
            0.9,
            Source::Document {
                name: "report.pdf".into(),
                page: Some(1),
            },
        );
        let n2 = Node::new(
            0,
            "Project Alpha".into(),
            "project".into(),
            "Main project".into(),
            0.85,
            Source::Document {
                name: "report.pdf".into(),
                page: Some(2),
            },
        );
        let n3 = Node::new(
            0,
            "Budget Q3".into(),
            "metric".into(),
            "Q3 budget allocation".into(),
            0.8,
            Source::Document {
                name: "finance.pdf".into(),
                page: Some(5),
            },
        );

        let id1 = kg.add_node(n1).unwrap();
        let id2 = kg.add_node(n2).unwrap();
        let id3 = kg.add_node(n3).unwrap();

        kg.add_edge(Edge::new(
            0,
            id1,
            id2,
            "works_on".into(),
            0.9,
            Source::Document {
                name: "report.pdf".into(),
                page: Some(1),
            },
        ))
        .unwrap();
        kg.add_edge(Edge::new(
            0,
            id2,
            id3,
            "has_budget".into(),
            0.85,
            Source::Document {
                name: "finance.pdf".into(),
                page: Some(5),
            },
        ))
        .unwrap();

        kg
    }

    #[test]
    fn test_lookup() {
        let kg = sample_graph();
        assert!(kg.lookup("Marco Bianchi").is_some());
        assert!(kg.lookup("marco bianchi").is_some());
        assert!(kg.lookup("Unknown Person").is_none());
    }

    #[test]
    fn test_lookup_plural_singular() {
        let mut kg = KnowledgeGraph::new();
        kg.add_node(Node::new(
            0,
            "Neural Networks".into(),
            "concept".into(),
            "test".into(),
            0.9,
            Source::Memory,
        ))
        .unwrap();

        // Singular matches plural
        assert!(kg.lookup("neural network").is_some());
        // Plural matches directly
        assert!(kg.lookup("neural networks").is_some());
    }

    #[test]
    fn test_lookup_substring() {
        let mut kg = KnowledgeGraph::new();
        kg.add_node(Node::new(
            0,
            "Cell Division Process".into(),
            "concept".into(),
            "test".into(),
            0.9,
            Source::Memory,
        ))
        .unwrap();

        // Substring match
        assert!(kg.lookup("cell division").is_some());
    }

    #[test]
    fn test_lookup_substring_prefers_the_oldest_node() {
        // Many graphs: each one iterates over its nodes in another order.
        for _ in 0..32 {
            let mut kg = KnowledgeGraph::new();
            let [oldest, _] = ["Cell Division Process", "Cell Division Rate"].map(|name| {
                kg.add_node(Node::new(
                    0,
                    name.into(),
                    "concept".into(),
                    "test".into(),
                    0.9,
                    Source::Memory,
                ))
                .unwrap()
            });
            assert_eq!(kg.lookup("cell division").unwrap().id, oldest);
        }
    }

    #[test]
    fn test_neighbors() {
        let kg = sample_graph();
        let marco = kg.lookup("Marco Bianchi").unwrap();
        let neighbors = kg.neighbors(marco.id);
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].node.name, "Project Alpha");
    }

    #[test]
    fn test_follow() {
        let kg = sample_graph();
        let marco = kg.lookup("Marco Bianchi").unwrap();
        let projects = kg.follow(marco.id, "works_on");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].node.name, "Project Alpha");
    }

    #[test]
    fn test_path() {
        let kg = sample_graph();
        let path = kg.path("Marco Bianchi", "Budget Q3");
        assert!(path.found);
        assert_eq!(path.length, 2);
        assert_eq!(path.nodes.len(), 3);
        assert_eq!(path.nodes[0].name, "Marco Bianchi");
        assert_eq!(path.nodes[1].name, "Project Alpha");
        assert_eq!(path.nodes[2].name, "Budget Q3");
    }

    #[test]
    fn test_path_not_found() {
        let mut kg = sample_graph();
        let n4 = Node::new(
            0,
            "Isolated Node".into(),
            "concept".into(),
            "Not connected".into(),
            0.5,
            Source::Memory,
        );
        kg.add_node(n4).unwrap();
        let path = kg.path("Marco Bianchi", "Isolated Node");
        assert!(!path.found);
    }

    #[test]
    fn test_explore() {
        let kg = sample_graph();
        let result = kg.explore("Project Alpha").unwrap();
        assert_eq!(result.entity.name, "Project Alpha");
        assert_eq!(result.relations.len(), 2); // Marco + Budget
    }

    #[test]
    fn test_ingest_with_dedup() {
        let mut kg = sample_graph();

        let extraction = ExtractionResult {
            entities: vec![
                ExtractedEntity {
                    name: "Marco Bianchi".into(), // should merge
                    entity_type: "person".into(),
                    definition: "Senior project manager at ACME Corp with 10 years experience"
                        .into(),
                    aliases: vec!["M. Bianchi".into()],
                    confidence: 0.95,
                    source: Source::Document {
                        name: "org.pdf".into(),
                        page: Some(1),
                    },
                    evidence: vec![],
                },
                ExtractedEntity {
                    name: "Sara Verdi".into(), // should add
                    entity_type: "person".into(),
                    definition: "Lead developer".into(),
                    aliases: vec![],
                    confidence: 0.9,
                    source: Source::Document {
                        name: "org.pdf".into(),
                        page: Some(2),
                    },
                    evidence: vec![],
                },
            ],
            relations: vec![ExtractedRelation {
                source: "Sara Verdi".into(),
                target: "Project Alpha".into(),
                relation_type: "works_on".into(),
                confidence: 0.85,
                source_ref: Source::Document {
                    name: "org.pdf".into(),
                    page: Some(2),
                },
                evidence: vec![],
            }],
        };

        let report = kg.ingest(&extraction);
        assert_eq!(report.merged, 1); // Marco merged
        assert_eq!(report.added, 1); // Sara added
        assert_eq!(report.edges_added, 1); // Sara->Project Alpha

        // Check Marco's definition was updated (longer one wins)
        let marco = kg.lookup("Marco Bianchi").unwrap();
        assert!(marco.definition.contains("Senior project manager"));

        // Check alias was added
        assert!(kg.lookup("M. Bianchi").is_some());
    }

    #[test]
    fn test_stats() {
        let kg = sample_graph();
        let stats = kg.stats();
        assert_eq!(stats.node_count, 3);
        assert_eq!(stats.edge_count, 2);
    }

    #[test]
    fn test_edge_dedup() {
        let mut kg = sample_graph();
        let marco = kg.lookup("Marco Bianchi").unwrap().id;
        let alpha = kg.lookup("Project Alpha").unwrap().id;

        // Try adding duplicate edge (same from, to, relation_type)
        let dup = Edge::new(
            0,
            marco,
            alpha,
            "works_on".into(),
            0.95,
            Source::Document {
                name: "new.pdf".into(),
                page: Some(3),
            },
        );
        let result = kg.add_edge(dup);
        assert!(result.is_ok());
        // Edge count should NOT increase (deduped)
        assert_eq!(kg.edges.len(), 2);
    }

    #[test]
    fn test_self_loop_rejected() {
        let mut kg = sample_graph();
        let marco = kg.lookup("Marco Bianchi").unwrap().id;

        let self_edge = Edge::new(0, marco, marco, "related_to".into(), 0.5, Source::Memory);
        assert!(kg.add_edge(self_edge).is_err());
    }

    #[test]
    fn test_ingest_edge_dedup_report() {
        let mut kg = sample_graph();

        let extraction = ExtractionResult {
            entities: vec![],
            relations: vec![
                ExtractedRelation {
                    source: "Marco Bianchi".into(),
                    target: "Project Alpha".into(),
                    relation_type: "works_on".into(),
                    confidence: 0.9,
                    source_ref: Source::Memory,
                    evidence: vec![],
                },
                ExtractedRelation {
                    source: "Marco Bianchi".into(),
                    target: "Project Alpha".into(),
                    relation_type: "works_on".into(),
                    confidence: 0.8,
                    source_ref: Source::Memory,
                    evidence: vec![],
                },
            ],
        };

        let report = kg.ingest(&extraction);
        assert_eq!(report.edges_added, 0); // both deduped (original already exists)
        assert_eq!(report.edges_deduped, 2);
    }

    #[test]
    fn test_definition_merge_by_confidence() {
        let mut kg = KnowledgeGraph::new();

        let n1 = Node::new(
            0,
            "AI".into(),
            "concept".into(),
            "Short def".into(),
            0.7,
            Source::Memory,
        );
        kg.add_node(n1).unwrap();

        let extraction = ExtractionResult {
            entities: vec![ExtractedEntity {
                name: "AI".into(),
                entity_type: "concept".into(),
                definition: "Better definition from higher confidence source".into(),
                aliases: vec![],
                confidence: 0.95,
                source: Source::Memory,
                evidence: vec![],
            }],
            relations: vec![],
        };

        let report = kg.ingest(&extraction);
        assert_eq!(report.merged, 1);

        let ai = kg.lookup("AI").unwrap();
        assert!(ai.definition.contains("Better definition"));
        assert_eq!(ai.confidence, 0.95);
    }

    fn code_node(name: &str, node_type: &str, file: &str, definition: &str) -> Node {
        let source = Source::CodeAnalysis { file: file.into() };
        Node::new(
            0,
            name.into(),
            node_type.into(),
            definition.into(),
            1.0,
            source,
        )
    }

    #[test]
    fn test_replace_file_nodes_keeps_what_is_still_there() {
        let code = |path: &str| Source::CodeAnalysis { file: path.into() };
        let mut kg = KnowledgeGraph::new();
        let mut add = |node: Node| kg.add_node(node).unwrap();
        let user = add(code_node("User", "Struct", "a.py", "class User:"));
        let make_user = add(code_node(
            "make_user",
            "Function",
            "a.py",
            "def make_user():",
        ));
        let file_a = add(code_node("a.py", "File", "a.py", ""));
        let helper = add(code_node("helper", "Function", "b.py", "def helper():"));
        let file_b = add(code_node("b.py", "File", "b.py", ""));
        let decision = add(Node::new(
            0,
            "Hash passwords".into(),
            "Decision".into(),
            String::new(),
            1.0,
            Source::Conversation,
        ));
        for (from, to, relation, source) in [
            (file_b, user, "uses_type", code("b.py")),
            (file_b, make_user, "calls", code("b.py")),
            (file_a, helper, "calls", code("a.py")),
            (decision, user, "affects", Source::Conversation),
            (decision, make_user, "affects", Source::Conversation),
        ] {
            kg.add_edge(Edge::new(0, from, to, relation.into(), 1.0, source))
                .unwrap();
        }

        // `make_user` is renamed to `create_user`; `User` changes.
        let ids = kg.replace_file_nodes(
            "a.py",
            vec![
                code_node("User", "Struct", "a.py", "class User(Base):"),
                code_node("create_user", "Function", "a.py", "def create_user():"),
                code_node("a.py", "File", "a.py", ""),
            ],
        );

        assert_eq!(ids[0], Some(user));
        assert_eq!(ids[2], Some(file_a));
        let create_user = ids[1].unwrap();
        assert!(![user, make_user, file_a, helper, file_b, decision].contains(&create_user));
        assert_eq!(kg.get_node(user).unwrap().definition, "class User(Base):");
        assert!(kg.get_node(make_user).is_none());
        assert!(kg.index_by_name["make_user"].is_empty());
        assert_eq!(kg.lookup("create_user").unwrap().id, create_user);
        assert!(kg.get_node(helper).is_some());

        // b.py's reference to User and the decision about it stay. The
        // edges to make_user go, and so does a.py's own reference edge.
        let edges: Vec<(NodeId, NodeId)> = kg.edges.iter().map(|e| (e.from, e.to)).collect();
        assert_eq!(edges, [(file_b, user), (decision, user)]);
        assert_eq!(kg.inbound_reference_count(user), 2);
        assert_eq!(kg.inbound_reference_count(helper), 0);
    }

    #[test]
    fn test_replace_file_nodes_matches_repeated_names_in_order() {
        let mut kg = KnowledgeGraph::new();
        let first = kg
            .add_node(code_node("get", "Method", "A.java", "get(int)"))
            .unwrap();
        let second = kg
            .add_node(code_node("get", "Method", "A.java", "get(String)"))
            .unwrap();
        let other_file = kg
            .add_node(code_node("get", "Method", "B.java", "get()"))
            .unwrap();

        let ids = kg.replace_file_nodes(
            "A.java",
            ["get(int)", "get(String)", "get(long)"]
                .map(|signature| code_node("get", "Method", "A.java", signature))
                .to_vec(),
        );

        assert_eq!(ids[..2], [Some(first), Some(second)]);
        assert!(ids[2].is_some_and(|id| id != other_file));
        assert_eq!(kg.nodes_by_type("Method").len(), 4);
    }

    // ── Reference edge tests ─────────────────────────

    fn node_id(kg: &KnowledgeGraph, name: &str) -> NodeId {
        kg.all_nodes()
            .find(|n| n.name == name)
            .unwrap_or_else(|| panic!("no node named {name}"))
            .id
    }

    #[test]
    fn test_reindex_with_references_creates_reference_edges() {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references("src/model.rs", "pub struct Node { pub confidence: f32 }");
        kg.reindex_file_with_references(
            "src/graph.rs",
            r#"
fn relevance(node: &Node) {
    let c = node.confidence;
}
"#,
        );
        let field_refs = kg.references_to(node_id(&kg, "Node.confidence"));
        assert_eq!(field_refs.len(), 1, "{field_refs:?}");
        assert_eq!(field_refs[0].source_file, "src/graph.rs");
        assert_eq!(
            field_refs[0].ref_type,
            crate::treesitter::RefType::ReadsField
        );

        // Every type identifier is a use, so the struct's own file, where
        // its name appears, counts too.
        let node_refs: Vec<(String, crate::treesitter::RefType)> = kg
            .references_to(node_id(&kg, "Node"))
            .into_iter()
            .map(|r| (r.source_file, r.ref_type))
            .collect();
        assert_eq!(
            node_refs,
            [
                ("src/model.rs".into(), crate::treesitter::RefType::UsesType),
                ("src/graph.rs".into(), crate::treesitter::RefType::UsesType),
            ]
        );
    }

    #[test]
    fn test_reindex_with_references_links_a_field_name_to_the_oldest_field() {
        // Many graphs: each one iterates over its nodes in another order.
        for _ in 0..32 {
            let mut kg = KnowledgeGraph::new();
            kg.reindex_file_with_references(
                "src/model.rs",
                "pub struct Node { pub id: u64, pub confidence: f32 }\n\
                 pub struct Edge { pub id: u64, pub confidence: f32 }",
            );
            kg.reindex_file_with_references(
                "src/graph.rs",
                "fn read(x: Unknown) { let a = x.id; let b = x.confidence; }",
            );
            // `id` is found by its suffix, `confidence` as a substring.
            for field in ["id", "confidence"] {
                let references =
                    |owner: &str| kg.references_to(node_id(&kg, &format!("{owner}.{field}")));
                assert_eq!(references("Node").len(), 1, "{field}");
                assert!(references("Edge").is_empty(), "{field}");
            }
        }
    }

    #[test]
    fn test_inbound_reference_count() {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references("src/model.rs", "pub fn target() {}");
        kg.reindex_file_with_references("src/a.rs", "fn a() { target(); }");
        kg.reindex_file_with_references("src/b.rs", "fn b() { target(); }");
        kg.reindex_file_with_references("src/c.rs", "fn c() { target(); }");

        assert_eq!(kg.inbound_reference_count(node_id(&kg, "target")), 3);
    }

    #[test]
    fn test_references_to() {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references("src/chunker.rs", "pub fn chunk_text(text: &str) {}");
        kg.reindex_file_with_references("src/boot.rs", "fn boot() { chunk_text(\"x\"); }");
        kg.reindex_file_with_references("src/graph.rs", "fn proc() { chunk_text(\"y\"); }");

        let files: Vec<String> = kg
            .references_to(node_id(&kg, "chunk_text"))
            .into_iter()
            .map(|r| r.source_file)
            .collect();
        assert_eq!(files, ["src/boot.rs", "src/graph.rs"]);
    }

    #[test]
    fn test_references_are_counted_per_node_not_per_name() {
        let mut kg = KnowledgeGraph::new();
        let file = |name: &str| Source::CodeAnalysis { file: name.into() };
        let mut add = |name: &str, node_type: &str, path: &str| {
            kg.add_node(Node::new(
                0,
                name.into(),
                node_type.into(),
                String::new(),
                1.0,
                file(path),
            ))
            .unwrap()
        };
        let config_a = add("Config", "Struct", "src/a.rs");
        let config_b = add("Config", "Struct", "src/b.rs");
        let user = add("src/user.rs", "File", "src/user.rs");
        kg.add_edge(Edge::new(
            0,
            user,
            config_b,
            "uses_type".into(),
            1.0,
            file("src/user.rs"),
        ))
        .unwrap();

        assert_eq!(kg.inbound_reference_count(config_a), 0);
        assert!(kg.references_to(config_a).is_empty());
        assert_eq!(kg.inbound_reference_count(config_b), 1);
        assert_eq!(kg.references_to(config_b)[0].source_file, "src/user.rs");
    }

    #[test]
    fn test_replace_code_analysis_keeps_facts_and_their_links() {
        let code = |path: &str| Source::CodeAnalysis { file: path.into() };
        let mut kg = KnowledgeGraph::new();
        let config = kg
            .add_node(Node::new(
                0,
                "Config".into(),
                "Struct".into(),
                "old".into(),
                1.0,
                code("src/a.rs"),
            ))
            .unwrap();
        let removed = kg
            .add_node(Node::new(
                0,
                "old_fn".into(),
                "Function".into(),
                String::new(),
                1.0,
                code("src/b.rs"),
            ))
            .unwrap();
        let decision = kg
            .add_node(Node::new(
                0,
                "Use TOML".into(),
                "Decision".into(),
                String::new(),
                1.0,
                Source::Conversation,
            ))
            .unwrap();
        for target in [config, removed] {
            kg.add_edge(Edge::new(
                0,
                decision,
                target,
                "affects".into(),
                1.0,
                Source::Conversation,
            ))
            .unwrap();
        }

        // Index the "same" project twice: the second run must not add to the first.
        for _ in 0..2 {
            kg.replace_code_analysis(|kg| {
                for (name, node_type) in [("Config", "Struct"), ("new_fn", "Function")] {
                    let node = Node::new(
                        0,
                        name.into(),
                        node_type.into(),
                        "new".into(),
                        1.0,
                        code("src/a.rs"),
                    );
                    kg.add_node(node).unwrap();
                }
            });
        }

        let mut names: Vec<&str> = kg.all_nodes().map(|n| n.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["Config", "Use TOML", "new_fn"]);
        assert_eq!(kg.lookup("config").unwrap().definition, "new");
        assert_eq!(kg.nodes_by_type("Function").len(), 1);

        // The decision still points at Config; its link to old_fn is gone.
        let linked: Vec<String> = kg
            .neighbors(decision)
            .into_iter()
            .map(|n| format!("{} {}", n.relation_type, n.node.name))
            .collect();
        assert_eq!(linked, ["affects Config"]);
        assert_eq!(kg.edges.len(), 1);
    }

    #[test]
    fn test_reindex_with_references_cleans_old_edges() {
        let mut kg = KnowledgeGraph::new();
        kg.reindex_file_with_references("src/model.rs", "pub fn target() {}");
        kg.reindex_file_with_references("src/a.rs", "fn a() { target(); }");
        assert_eq!(kg.inbound_reference_count(node_id(&kg, "target")), 1);

        // Reindex a.rs without the call
        kg.reindex_file_with_references("src/a.rs", "fn a() { }");
        assert_eq!(kg.inbound_reference_count(node_id(&kg, "target")), 0);
    }
}
