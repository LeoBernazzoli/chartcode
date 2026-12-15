use crate::chunker;
use crate::claude_parser;
use crate::config::Config;
use crate::graph::KnowledgeGraph;
use crate::model::{Node, Source};
use crate::tier::ImportanceTier;
use crate::treesitter;
use std::collections::{HashMap, HashSet};
use std::path::Path;

fn normalize_code_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .strip_prefix("./")
        .unwrap_or(&normalized)
        .to_string()
}

/// Check if a file path is inside a dependency/build directory that should be skipped.
fn is_dependency_path(path: &str) -> bool {
    let normalized = normalize_code_path(path);
    let skip_dirs = [
        "node_modules",
        ".next",
        "dist",
        "build",
        "target",
        "__pycache__",
        ".venv",
        "venv",
        "env",
        ".git",
        "vendor",
        ".tox",
        "site-packages",
        ".mypy_cache",
        ".pytest_cache",
        "coverage",
        ".nuxt",
        ".output",
        "out",
        ".svelte-kit",
    ];
    normalized
        .split('/')
        .any(|component| skip_dirs.contains(&component))
}

#[derive(Debug)]
pub struct BootstrapReport {
    pub files_indexed: usize,
    pub code_entities: usize,
    pub conversations_found: usize,
    pub conversation_texts: Vec<(String, String)>, // (session_id, text) for Haiku extraction
    pub document_chunks: Vec<(String, String)>,    // (doc_path, chunk_text) for Haiku extraction
}

#[derive(Debug)]
struct ParsedCodeFile {
    path: String,
    entities: Vec<treesitter::CodeEntity>,
    references: Vec<treesitter::CodeReference>,
    imports: Vec<String>,
}

#[derive(Debug, Clone)]
struct IndexedEntity {
    id: u64,
    name: String,
    node_type: String,
    file: String,
}

fn entity_lookup_keys(name: &str) -> Vec<String> {
    let short = name
        .rsplit("::")
        .next()
        .unwrap_or(name)
        .rsplit('.')
        .next()
        .unwrap_or(name);
    if short == name {
        vec![name.to_string()]
    } else {
        vec![name.to_string(), short.to_string()]
    }
}

fn insert_lookup_index(index: &mut HashMap<String, Vec<usize>>, key: String, candidate_idx: usize) {
    let entry = index.entry(key).or_default();
    if entry.last().copied() != Some(candidate_idx) {
        entry.push(candidate_idx);
    }
}

fn collect_parsed_code_files(base_dir: &Path) -> Vec<ParsedCodeFile> {
    let supported_extensions = ["rs", "py", "ts", "tsx", "js", "jsx", "go", "java", "cs"];
    let mut parsed_files = Vec::new();

    for entry in ignore::WalkBuilder::new(base_dir).hidden(false).build() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !supported_extensions.contains(&ext) {
            continue;
        }
        let relative_path = path.strip_prefix(base_dir).unwrap_or(path);
        let raw_path = relative_path.to_string_lossy().to_string();
        if is_dependency_path(&raw_path) {
            continue;
        }
        let code = match std::fs::read_to_string(path) {
            Ok(code) => code,
            Err(_) => continue,
        };
        let path_str = normalize_code_path(&raw_path);
        let (entities, references) = treesitter::parse_file(&code, &path_str);
        let imports = entities
            .iter()
            .filter(|entity| entity.entity_type == "Import")
            .map(|entity| entity.name.clone())
            .collect();
        parsed_files.push(ParsedCodeFile {
            path: path_str,
            entities,
            references,
            imports,
        });
    }

    parsed_files
}

fn build_unique_global_lookup(
    entities_by_lookup: &HashMap<String, Vec<usize>>,
    indexed_entities: &[IndexedEntity],
) -> HashMap<String, usize> {
    let mut unique = HashMap::new();
    for (key, candidates) in entities_by_lookup {
        let mut matched_idx: Option<usize> = None;
        let mut ambiguous = false;
        for candidate_idx in candidates {
            let candidate = &indexed_entities[*candidate_idx];
            if candidate.node_type == "Import" || candidate.node_type == "File" {
                continue;
            }
            if let Some(existing_idx) = matched_idx {
                if indexed_entities[existing_idx].id != candidate.id {
                    ambiguous = true;
                    break;
                }
            } else {
                matched_idx = Some(*candidate_idx);
            }
        }
        if !ambiguous && let Some(candidate_idx) = matched_idx {
            unique.insert(key.clone(), candidate_idx);
        }
    }
    unique
}

/// Index the code under the current directory. See [`bootstrap_code_at`].
pub fn bootstrap_code(kg: &mut KnowledgeGraph) -> (usize, usize) {
    let base_dir = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    bootstrap_code_at(kg, &base_dir)
}

/// Index every supported source file under `base_dir` with tree-sitter:
/// definitions become nodes and resolved references become edges from the
/// referencing file. Earlier code analysis is replaced, recorded facts are
/// kept. Returns the number of files and of parsed entities.
pub fn bootstrap_code_at(kg: &mut KnowledgeGraph, base_dir: &Path) -> (usize, usize) {
    kg.replace_code_analysis(|kg| index_code(kg, base_dir))
}

fn index_code(kg: &mut KnowledgeGraph, base_dir: &Path) -> (usize, usize) {
    let parsed_files = collect_parsed_code_files(base_dir);
    let all_files: HashSet<String> = parsed_files.iter().map(|file| file.path.clone()).collect();

    // Pass 1: every definition, so that references can point anywhere.
    let defs = add_definitions(kg, &parsed_files);

    // Pass 2: resolve references, from the closest scope outwards.
    let package_map = package_entry_points(base_dir, &parsed_files, &all_files);
    let import_map = build_import_map(&parsed_files, &package_map, &all_files);
    let transitive_import_map = transitive_imports(&import_map);
    let unique_global_lookup = build_unique_global_lookup(&defs.by_lookup, &defs.entities);

    for parsed_file in &parsed_files {
        let file = parsed_file.path.as_str();
        let file_node_id = add_file_node(kg, file);
        if file_node_id == 0 {
            continue;
        }

        for imp in &parsed_file.imports {
            for target_id in wildcard_import_targets(imp, file, &package_map, &all_files, &defs) {
                add_reference_edge(kg, file_node_id, target_id, "uses_type", file);
            }
        }

        let imports = import_map.get(file);
        let transitive = transitive_import_map.get(file);
        for reference in &parsed_file.references {
            let target = resolve_reference(
                &reference.target_name,
                file,
                imports,
                transitive,
                &defs,
                &unique_global_lookup,
            );
            if let Some(target_idx) = target {
                let relation = reference.ref_type.relation_type();
                add_reference_edge(
                    kg,
                    file_node_id,
                    defs.entities[target_idx].id,
                    relation,
                    file,
                );
            }
        }
    }

    let entities = parsed_files.iter().map(|file| file.entities.len()).sum();
    (parsed_files.len(), entities)
}

/// Definitions added to the graph, indexed for reference resolution.
struct Definitions {
    entities: Vec<IndexedEntity>,
    /// File path -> indexes into `entities`.
    by_file: HashMap<String, Vec<usize>>,
    /// Full and short name -> indexes into `entities`.
    by_lookup: HashMap<String, Vec<usize>>,
}

impl Definitions {
    /// First of `candidates` defined in a file that `in_scope` accepts.
    fn find(&self, candidates: &[usize], in_scope: impl Fn(&str) -> bool) -> Option<usize> {
        candidates.iter().copied().find(|&idx| {
            let entity = &self.entities[idx];
            entity.node_type != "File" && entity.node_type != "Import" && in_scope(&entity.file)
        })
    }
}

/// Add every parsed entity as a node. Imports become nodes too, but are not
/// candidates for reference resolution.
fn add_definitions(kg: &mut KnowledgeGraph, parsed_files: &[ParsedCodeFile]) -> Definitions {
    let mut defs = Definitions {
        entities: Vec::new(),
        by_file: HashMap::new(),
        by_lookup: HashMap::new(),
    };
    for parsed_file in parsed_files {
        for entity in &parsed_file.entities {
            let mut node = Node::new(
                0,
                entity.name.clone(),
                entity.entity_type.clone(),
                entity.definition.clone(),
                1.0,
                Source::CodeAnalysis {
                    file: parsed_file.path.clone(),
                },
            );
            node.tier = ImportanceTier::Minor;
            let Ok(node_id) = kg.add_node(node) else {
                continue;
            };
            if entity.entity_type == "Import" {
                continue;
            }

            let candidate_idx = defs.entities.len();
            defs.entities.push(IndexedEntity {
                id: node_id,
                name: entity.name.clone(),
                node_type: entity.entity_type.clone(),
                file: parsed_file.path.clone(),
            });
            defs.by_file
                .entry(parsed_file.path.clone())
                .or_default()
                .push(candidate_idx);
            for key in entity_lookup_keys(&entity.name) {
                insert_lookup_index(&mut defs.by_lookup, key, candidate_idx);
            }
        }
    }
    defs
}

/// Add the node that stands for a source file. Returns its id, or 0.
fn add_file_node(kg: &mut KnowledgeGraph, path: &str) -> u64 {
    let mut node = Node::new(
        0,
        path.to_string(),
        "File".to_string(),
        format!("Source file {}", path),
        1.0,
        Source::CodeAnalysis {
            file: path.to_string(),
        },
    );
    node.tier = ImportanceTier::Minor;
    kg.add_node(node).unwrap_or(0)
}

fn add_reference_edge(kg: &mut KnowledgeGraph, from: u64, to: u64, relation: &str, file: &str) {
    if from == to {
        return;
    }
    let edge = crate::model::Edge::new(
        0,
        from,
        to,
        relation.to_string(),
        1.0,
        Source::CodeAnalysis {
            file: file.to_string(),
        },
    );
    let _ = kg.add_edge(edge);
}

/// The definition a reference names, looked up from the closest scope
/// outwards (inspired by GitNexus):
///
/// 1. the referencing file itself;
/// 2. files it imports, then files those re-export from (one hop);
/// 3. the whole project, only if the name has 4+ characters and exactly
///    one definition.
fn resolve_reference(
    target_name: &str,
    file: &str,
    imports: Option<&HashSet<String>>,
    transitive_imports: Option<&HashSet<String>>,
    defs: &Definitions,
    unique_global_lookup: &HashMap<String, usize>,
) -> Option<usize> {
    let candidates = defs.by_lookup.get(target_name)?;
    let defined_in = |files: Option<&HashSet<String>>| {
        let files = files?;
        defs.find(candidates, |candidate_file| files.contains(candidate_file))
    };
    defs.find(candidates, |candidate_file| candidate_file == file)
        .or_else(|| defined_in(imports))
        .or_else(|| defined_in(transitive_imports))
        .or_else(|| {
            if target_name.len() >= 4 {
                unique_global_lookup.get(target_name).copied()
            } else {
                None
            }
        })
}

/// Definitions that a Python `from module import *` makes visible in a
/// file: the public (not `_`-prefixed) definitions of the imported file.
fn wildcard_import_targets(
    import_text: &str,
    file: &str,
    package_map: &HashMap<String, String>,
    all_files: &HashSet<String>,
    defs: &Definitions,
) -> Vec<u64> {
    let first_line = import_text.lines().next().unwrap_or("");
    // Not JS/TS `import * as ns from '...'`: a namespace import, whose uses
    // are resolved as ordinary references.
    if !(first_line.starts_with("from ") && first_line.contains("import *")) {
        return Vec::new();
    }
    let module_name = extract_module_from_import(import_text);
    let Some(source_file) = package_map
        .get(&module_name)
        .cloned()
        .or_else(|| resolve_import_to_file(&module_name, file, all_files))
    else {
        return Vec::new();
    };
    defs.by_file
        .get(&source_file)
        .into_iter()
        .flatten()
        .map(|&idx| &defs.entities[idx])
        .filter(|entity| {
            entity.node_type != "File"
                && entity.node_type != "Import"
                && !entity.name.starts_with('_')
        })
        .map(|entity| entity.id)
        .collect()
}

/// For each file, the project files its imports resolve to.
fn build_import_map(
    parsed_files: &[ParsedCodeFile],
    package_map: &HashMap<String, String>,
    all_files: &HashSet<String>,
) -> HashMap<String, HashSet<String>> {
    let mut import_map = HashMap::new();
    for parsed_file in parsed_files {
        let mut imported_files = HashSet::new();
        for imp in &parsed_file.imports {
            // "from models import User" -> "models", "./models" stays as is,
            // "use crate::model::Node" -> "model"
            let module_name = extract_module_from_import(imp);
            // Monorepo package names: @trpc/server -> packages/server/src/index.ts
            if let Some(package_file) = package_map.get(&module_name) {
                imported_files.insert(package_file.clone());
            }
            if let Some(resolved) =
                resolve_import_to_file(&module_name, &parsed_file.path, all_files)
            {
                imported_files.extend(imported_submodules(imp, &resolved, all_files));
                imported_files.insert(resolved);
            }
        }
        if !imported_files.is_empty() {
            import_map.insert(parsed_file.path.clone(), imported_files);
        }
    }
    import_map
}

/// Submodules named in `from package import a, b` when `package` resolved
/// to its `__init__.py` or `index` file: `from rest_framework import
/// serializers` also imports `rest_framework/serializers.py`.
fn imported_submodules(
    import_text: &str,
    package_file: &str,
    all_files: &HashSet<String>,
) -> Vec<String> {
    let first_line = import_text.lines().next().unwrap_or("");
    if !first_line.contains(" import ") || first_line.starts_with("import ") {
        return Vec::new();
    }
    let is_package_index = ["__init__.py", "index.ts", "index.js"]
        .iter()
        .any(|index| package_file.ends_with(index));
    let package_dir = Path::new(package_file)
        .parent()
        .map(|dir| normalize_code_path(&dir.to_string_lossy()))
        .unwrap_or_default();
    if !is_package_index || package_dir.is_empty() {
        return Vec::new();
    }

    let names = first_line.split(" import ").last().unwrap_or("");
    names
        .split(',')
        .filter_map(|part| {
            let name = part
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('(')
                .trim();
            // Lowercase names are modules; capitalized ones are classes.
            let is_module = name.chars().next().is_some_and(|c| c.is_lowercase());
            if is_module {
                resolve_import_to_file(name, package_file, all_files)
            } else {
                None
            }
        })
        .collect()
}

/// Files reachable through one re-export: for each file, the files that
/// its imported files import.
fn transitive_imports(
    import_map: &HashMap<String, HashSet<String>>,
) -> HashMap<String, HashSet<String>> {
    let mut transitive_map = HashMap::new();
    for (file, imports) in import_map {
        let second_hop: HashSet<String> = imports
            .iter()
            .filter_map(|imported_file| import_map.get(imported_file))
            .flatten()
            .cloned()
            .collect();
        if !second_hop.is_empty() {
            transitive_map.insert(file.clone(), second_hop);
        }
    }
    transitive_map
}

/// Entry files of the JavaScript/TypeScript packages in the project, keyed
/// by package name (and `name/subpath` for subpath exports), read from the
/// `package.json` files in the directories that contain code.
fn package_entry_points(
    base_dir: &Path,
    parsed_files: &[ParsedCodeFile],
    all_files: &HashSet<String>,
) -> HashMap<String, String> {
    let mut entry_points = HashMap::new();
    let mut checked_dirs: HashSet<String> = HashSet::new();
    for parsed_file in parsed_files {
        let mut dir = Path::new(&parsed_file.path).parent();
        while let Some(d) = dir {
            let package_dir = normalize_code_path(&d.to_string_lossy());
            if !checked_dirs.insert(package_dir.clone()) {
                break;
            }
            let manifest = std::fs::read_to_string(base_dir.join(d).join("package.json"))
                .ok()
                .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok());
            if let Some(manifest) = manifest {
                add_package_entry_points(&mut entry_points, &manifest, &package_dir, all_files);
            }
            dir = d.parent();
        }
    }
    entry_points
}

/// Record the entry points one `package.json` declares: `exports["."]`,
/// else `main`, else `src/index.ts`; then its subpath exports.
fn add_package_entry_points(
    entry_points: &mut HashMap<String, String>,
    manifest: &serde_json::Value,
    package_dir: &str,
    all_files: &HashSet<String>,
) {
    let Some(name) = manifest.get("name").and_then(|n| n.as_str()) else {
        return;
    };
    let in_package = |path: &str| {
        let path = path.trim_start_matches("./");
        normalize_code_path(&if package_dir.is_empty() {
            path.to_string()
        } else {
            format!("{}/{}", package_dir, path)
        })
    };

    let exports = manifest.get("exports");
    let main_entry = exports
        .and_then(|e| {
            e.get(".")
                .and_then(|dot| export_target(dot, &["import", "default", "require"]))
                .or_else(|| e.as_str().map(String::from))
        })
        .or_else(|| {
            manifest
                .get("main")
                .and_then(|m| m.as_str())
                .map(String::from)
        })
        .unwrap_or_else(|| "src/index.ts".to_string());
    let Some(main_file) = resolve_package_entry(
        &in_package(&main_entry),
        &in_package("src/index"),
        all_files,
    ) else {
        return;
    };
    entry_points.insert(name.to_string(), main_file);

    for (subpath, target) in exports.and_then(|e| e.as_object()).into_iter().flatten() {
        if subpath == "." || subpath == "./package.json" {
            continue;
        }
        if let Some(target) = export_target(target, &["import", "default"]) {
            let file = in_package(&target);
            if all_files.contains(&file) {
                let key = format!("{}/{}", name, subpath.trim_start_matches("./"));
                entry_points.insert(key, file);
            }
        }
    }
}

/// The file an `exports` entry points to: a string, or the first of
/// `conditions` present in a conditions object, if that is a string.
fn export_target(entry: &serde_json::Value, conditions: &[&str]) -> Option<String> {
    entry.as_str().map(String::from).or_else(|| {
        conditions
            .iter()
            .find_map(|condition| entry.get(*condition))
            .and_then(|target| target.as_str())
            .map(String::from)
    })
}

/// Find a package's entry file in the project: `entry` itself, or, since
/// it often names build output, the source file with the same stem or the
/// package's `src/index`.
fn resolve_package_entry(
    entry: &str,
    src_index: &str,
    all_files: &HashSet<String>,
) -> Option<String> {
    if all_files.contains(entry) {
        return Some(entry.to_string());
    }
    let stem = entry
        .trim_end_matches(".js")
        .trim_end_matches(".cjs")
        .trim_end_matches(".mjs")
        .trim_end_matches(".ts")
        .trim_end_matches(".tsx");
    [".ts", ".tsx", ".js", "/index.ts", "/index.js"]
        .iter()
        .flat_map(|ext| [format!("{}{}", stem, ext), format!("{}{}", src_index, ext)])
        .map(|candidate| normalize_code_path(&candidate))
        .find(|candidate| all_files.contains(candidate))
}

/// The module an import statement loads, as written:
///
/// - Python: `from models import User` and `import models` -> `models`
/// - JS/TS: `import { User } from './models'` -> `./models`, also when the
///   statement spans several lines
/// - Rust: `use crate::model::Node` -> `model`
fn extract_module_from_import(import_text: &str) -> String {
    let text = import_text.lines().next().unwrap_or("").trim();

    if let Some(module) = text.strip_prefix("from ")
        && let Some(idx) = module.find(" import")
    {
        return module[..idx].trim().to_string();
    }

    // Before `import x`: JS/TS imports start with `import` too.
    if let Some(source) = js_module_source(import_text) {
        return source;
    }

    if let Some(modules) = text.strip_prefix("import ") {
        return modules.split(',').next().unwrap_or("").trim().to_string();
    }

    // Rust: "use crate::model::Node" → "model"
    if text.starts_with("use ") {
        let parts: Vec<&str> = text
            .strip_prefix("use ")
            .unwrap_or("")
            .trim_end_matches(';')
            .split("::")
            .collect();
        if parts.len() >= 2 {
            // Skip "crate", "self", "super"
            for part in &parts {
                let p = part.trim();
                if p != "crate" && p != "self" && p != "super" && !p.is_empty() {
                    return p.to_string();
                }
            }
        }
    }

    text.to_string()
}

/// The quoted module after the last `from` of a JavaScript or TypeScript
/// import or re-export, if there is one.
fn js_module_source(import_text: &str) -> Option<String> {
    let tokens: Vec<&str> = import_text.split_whitespace().collect();
    let from = tokens.iter().rposition(|&token| token == "from")?;
    let source = tokens.get(from + 1)?.trim_end_matches(';');
    let quote = source.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    source
        .strip_prefix(quote)?
        .strip_suffix(quote)
        .map(String::from)
}

/// Resolve a module name to a file path.
fn resolve_import_to_file(
    module_name: &str,
    current_file: &str,
    all_files: &HashSet<String>,
) -> Option<String> {
    if module_name.is_empty() {
        return None;
    }

    let current_dir = std::path::Path::new(current_file)
        .parent()
        .map(|p| normalize_code_path(&p.to_string_lossy()))
        .unwrap_or_default();

    // Relative import: ./models, ../utils, .module
    let is_relative = module_name.starts_with('.') || module_name.starts_with("./");

    if is_relative {
        let clean = module_name.trim_start_matches("./").trim_start_matches('.');
        let base = if current_dir.is_empty() {
            clean.to_string()
        } else {
            format!("{}/{}", current_dir, clean)
        };

        // Try extensions
        for ext in &[
            ".py", ".ts", ".tsx", ".js", ".jsx", ".rs", ".go", ".java", ".cs",
        ] {
            let candidate = normalize_code_path(&format!("{}{}", base, ext));
            if all_files.contains(&candidate) {
                return Some(candidate);
            }
        }
        // Try as directory with index
        for idx in &["index.ts", "index.js", "index.tsx", "__init__.py", "mod.rs"] {
            let candidate = normalize_code_path(&format!("{}/{}", base, idx));
            if all_files.contains(&candidate) {
                return Some(candidate);
            }
        }
    }

    // Bare module: try proximity (same directory first, like Python)
    let module_path = module_name.replace('.', "/");

    // Same directory
    if !current_dir.is_empty() {
        for ext in &[
            ".py", ".ts", ".tsx", ".js", ".jsx", ".rs", ".go", ".java", ".cs",
        ] {
            let candidate = normalize_code_path(&format!("{}/{}{}", current_dir, module_path, ext));
            if all_files.contains(&candidate) {
                return Some(candidate);
            }
        }
        // Package directory
        for idx in &["__init__.py", "index.ts", "index.js", "mod.rs"] {
            let candidate =
                normalize_code_path(&format!("{}/{}/{}", current_dir, module_path, idx));
            if all_files.contains(&candidate) {
                return Some(candidate);
            }
        }
    }

    // Global suffix search: find any file ending with the module path
    let suffix_py = format!("{}.py", module_path);
    let suffix_ts = format!("{}.ts", module_path);
    let suffix_tsx = format!("{}.tsx", module_path);
    let suffix_rs = format!("{}.rs", module_path);
    let suffix_init = format!("{}/__init__.py", module_path); // Python packages
    let suffix_index_ts = format!("{}/index.ts", module_path); // TS packages
    let suffix_index_js = format!("{}/index.js", module_path); // JS packages
    let suffix_mod_rs = format!("{}/mod.rs", module_path); // Rust modules
    for file in all_files {
        if file.ends_with(&suffix_py)
            || file.ends_with(&suffix_ts)
            || file.ends_with(&suffix_tsx)
            || file.ends_with(&suffix_rs)
            || file.ends_with(&suffix_init)
            || file.ends_with(&suffix_index_ts)
            || file.ends_with(&suffix_index_js)
            || file.ends_with(&suffix_mod_rs)
        {
            return Some(file.clone());
        }
    }

    None
}

/// CHANNEL 2: Parse all Claude Code conversations. Deterministic parsing (0 tokens).
/// Returns Vec<(session_id, text)> ready for Haiku semantic extraction.
pub fn bootstrap_conversations(project_path: &Path) -> Vec<(String, String)> {
    let conversation_files = claude_parser::find_conversations(project_path);
    let mut results = Vec::new();

    for path in conversation_files {
        if let Some(conv) = claude_parser::parse_conversation(&path) {
            // Skip automated sessions
            if conv.is_automated() || conv.messages.len() < 3 {
                continue;
            }
            let text = conv.substantive_text(50000);
            if !text.is_empty() {
                results.push((conv.session_id.clone(), text));
            }
        }
    }
    results
}

/// CHANNEL 3: Process business documents. Returns chunked text for Haiku extraction.
pub fn bootstrap_documents(config: &Config) -> Vec<(String, String)> {
    let mut results = Vec::new();
    for doc_path in &config.sources.documents {
        if let Ok(content) = std::fs::read_to_string(doc_path) {
            let chunks = chunker::chunk_text(&content, 4000, 500);
            for chunk in chunks {
                results.push((doc_path.clone(), chunk.text));
            }
        }
    }
    results
}

/// Full bootstrap: runs all three channels.
/// Code indexing is done entirely in Rust (deterministic, 0 tokens).
/// Conversations and documents produce text that needs to be passed to Haiku
/// for semantic extraction (done by the /chartcode:start skill which orchestrates LLM calls).
pub fn bootstrap(kg: &mut KnowledgeGraph, config: &Config, project_path: &Path) -> BootstrapReport {
    let (files, code_entities) = bootstrap_code_at(kg, project_path);

    let conversation_texts = if config.sources.conversations {
        bootstrap_conversations(project_path)
    } else {
        vec![]
    };

    let document_chunks = bootstrap_documents(config);

    BootstrapReport {
        files_indexed: files,
        code_entities,
        conversations_found: conversation_texts.len(),
        conversation_texts,
        document_chunks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::impact::reference_files_for_entity;
    use tempfile::tempdir;

    #[test]
    fn test_normalize_code_path() {
        assert_eq!(normalize_code_path("./src/main.rs"), "src/main.rs");
        assert_eq!(normalize_code_path("src\\main.rs"), "src/main.rs");
        assert_eq!(normalize_code_path("src/main.rs"), "src/main.rs");
    }

    #[test]
    fn test_extract_module_from_import() {
        let cases = [
            ("from models import User", "models"),
            ("from app.models import (\n    User,\n)", "app.models"),
            ("import os, sys", "os"),
            ("import { User } from './models';", "./models"),
            (
                "import {\n  initTRPC,\n  TRPCError,\n} from \"@trpc/server\";",
                "@trpc/server",
            ),
            ("import Default from 'module'", "module"),
            ("export { User } from './models'", "./models"),
            ("use crate::model::Node;", "model"),
        ];
        for (import, module) in cases {
            assert_eq!(extract_module_from_import(import), module, "{import}");
        }
    }

    #[test]
    fn test_entity_lookup_keys_include_short_name_once() {
        assert_eq!(entity_lookup_keys("Node"), vec!["Node".to_string()]);
        assert_eq!(
            entity_lookup_keys("User.password_hash"),
            vec![
                "User.password_hash".to_string(),
                "password_hash".to_string()
            ]
        );
    }

    #[test]
    fn test_bootstrap_code_on_self() {
        // Bootstrap this repository itself
        let mut kg = KnowledgeGraph::new();
        let (files, entities) = bootstrap_code(&mut kg);

        // We should find our own source files
        assert!(files > 0, "Should index at least one .rs file");
        assert!(entities > 0, "Should extract at least one entity");

        // Verify we can find known entities from our codebase
        let has_knowledge_graph = kg.all_nodes().any(|n| n.name == "KnowledgeGraph");
        assert!(
            has_knowledge_graph,
            "Should find KnowledgeGraph struct in our code"
        );
    }

    #[test]
    fn test_bootstrap_code_entities_are_code_analysis_source() {
        let mut kg = KnowledgeGraph::new();
        bootstrap_code(&mut kg);

        for node in kg.all_nodes() {
            assert!(
                matches!(node.source, Source::CodeAnalysis { .. }),
                "All bootstrapped entities should have CodeAnalysis source"
            );
            assert_eq!(
                node.tier,
                ImportanceTier::Minor,
                "Code entities should be Minor tier"
            );
        }
    }

    #[test]
    fn test_bootstrap_java_same_package_type_reference_resolution() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("OwnerRepository.java"),
            r#"
package com.example;

public interface OwnerRepository {}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("OwnerController.java"),
            r#"
package com.example;

class OwnerController {
    private final OwnerRepository owners;

    OwnerController(OwnerRepository owners) {
        this.owners = owners;
    }
}
"#,
        )
        .unwrap();

        let mut kg = KnowledgeGraph::new();
        let (files, entities) = bootstrap_code_at(&mut kg, dir.path());

        assert_eq!(files, 2, "Should index both Java files");
        assert!(entities > 0, "Should extract Java entities");

        let references = reference_files_for_entity(&kg, "OwnerRepository");
        assert!(
            references.contains("OwnerController.java"),
            "Expected OwnerController.java to reference OwnerRepository, got {:?}",
            references
        );
    }

    #[test]
    fn test_bootstrap_resolves_monorepo_package_imports() {
        let dir = tempdir().unwrap();
        let write = |path: &str, content: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        };
        write(
            "packages/lib/package.json",
            r#"{"name": "@acme/lib", "main": "dist/index.js"}"#,
        );
        write("packages/lib/src/index.ts", "export function shared() {}\n");
        // A second `shared`, so that only the import can pick the right one.
        write(
            "packages/other/src/shared.ts",
            "export function shared() {}\n",
        );
        write(
            "packages/app/src/main.ts",
            "import { shared } from '@acme/lib';\nshared();\n",
        );

        let mut kg = KnowledgeGraph::new();
        bootstrap_code_at(&mut kg, dir.path());

        let referencing_files = |file: &str| -> Vec<String> {
            let node = kg
                .all_nodes()
                .find(|n| {
                    n.name == "shared"
                        && matches!(&n.source, Source::CodeAnalysis { file: f } if f == file)
                })
                .unwrap();
            let mut files: Vec<String> = kg
                .references_to(node.id)
                .into_iter()
                .map(|r| r.source_file)
                .collect();
            files.dedup();
            files
        };
        assert_eq!(
            referencing_files("packages/lib/src/index.ts"),
            ["packages/app/src/main.ts"]
        );
        assert!(referencing_files("packages/other/src/shared.ts").is_empty());
    }

    #[test]
    fn test_bootstrap_twice_replaces_the_code_graph() {
        let dir = tempdir().unwrap();
        std::fs::write(dir.path().join("a.py"), "class User:\n    pass\n").unwrap();
        std::fs::write(
            dir.path().join("b.py"),
            "from a import User\n\n\ndef make():\n    return User()\n",
        )
        .unwrap();

        let mut kg = KnowledgeGraph::new();
        bootstrap_code_at(&mut kg, dir.path());
        let first = (kg.stats().node_count, kg.stats().edge_count);
        bootstrap_code_at(&mut kg, dir.path());
        assert_eq!((kg.stats().node_count, kg.stats().edge_count), first);
    }

    #[test]
    fn test_bootstrap_documents_with_nonexistent() {
        let config = Config {
            sources: crate::config::SourcesConfig {
                conversations: false,
                documents: vec!["nonexistent.md".into()],
            },
        };

        let chunks = bootstrap_documents(&config);
        assert!(chunks.is_empty()); // gracefully handles missing files
    }

    #[test]
    fn test_bootstrap_documents_with_real_file() {
        let config = Config {
            sources: crate::config::SourcesConfig {
                conversations: false,
                documents: vec!["README.md".into()],
            },
        };

        let chunks = bootstrap_documents(&config);
        // README.md exists in our project
        if std::path::Path::new("README.md").exists() {
            assert!(!chunks.is_empty());
            assert_eq!(chunks[0].0, "README.md");
        }
    }

    #[test]
    fn test_full_bootstrap_report() {
        let mut kg = KnowledgeGraph::new();
        let config = Config {
            sources: crate::config::SourcesConfig {
                conversations: false,
                documents: vec![],
            },
        };

        let report = bootstrap(&mut kg, &config, Path::new("."));
        assert!(report.files_indexed > 0);
        assert!(report.code_entities > 0);
        assert!(report.conversation_texts.is_empty()); // disabled
        assert!(report.document_chunks.is_empty()); // none configured
    }

    /// Referencing file and relation of each code reference to the entity
    /// named `name`, sorted.
    fn references_to_entity(kg: &KnowledgeGraph, name: &str) -> Vec<(String, String)> {
        let node = kg
            .all_nodes()
            .find(|n| n.name == name)
            .unwrap_or_else(|| panic!("no entity named {name}"));
        let mut references: Vec<(String, String)> = kg
            .references_to(node.id)
            .into_iter()
            .map(|r| (r.source_file, r.ref_type.relation_type().to_string()))
            .collect();
        references.sort();
        references
    }

    #[test]
    fn test_bootstrap_java_links_method_calls_and_field_access() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("Widget.java"),
            r#"
package demo;

public class Widget {
    public int size;

    public int compute() {
        return size * 2;
    }
}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("User.java"),
            r#"
package demo;

public class User {
    public int run() {
        Widget w = new Widget();
        w.size = 3;
        int s = w.size;
        return w.compute();
    }
}
"#,
        )
        .unwrap();

        let mut kg = KnowledgeGraph::new();
        bootstrap_code_at(&mut kg, dir.path());

        let from_user = |relation: &str| ("User.java".to_string(), relation.to_string());
        assert_eq!(
            references_to_entity(&kg, "Widget"),
            [from_user("uses_type")]
        );
        assert_eq!(
            references_to_entity(&kg, "Widget.size"),
            [from_user("reads"), from_user("writes")]
        );
        assert_eq!(references_to_entity(&kg, "compute"), [from_user("calls")]);
    }

    #[test]
    fn test_bootstrap_csharp_links_calls_types_and_member_access() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("Widget.cs"),
            r#"
namespace Demo
{
    public class Widget
    {
        public int Size;

        public int Compute()
        {
            return Size * 2;
        }
    }
}
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("User.cs"),
            r#"
namespace Demo
{
    public class User
    {
        public int Run(Widget x)
        {
            var w = new Widget();
            x.Size = 3;
            int s = w.Size;
            return w.Compute();
        }
    }
}
"#,
        )
        .unwrap();

        let mut kg = KnowledgeGraph::new();
        bootstrap_code_at(&mut kg, dir.path());

        let from_user = |relation: &str| ("User.cs".to_string(), relation.to_string());
        assert_eq!(
            references_to_entity(&kg, "Widget"),
            [from_user("uses_type")]
        );
        assert_eq!(
            references_to_entity(&kg, "Widget.Size"),
            [from_user("reads"), from_user("writes")]
        );
        assert_eq!(references_to_entity(&kg, "Compute"), [from_user("calls")]);
    }
}
