use crate::chunker;
use crate::claude_parser;
use crate::config::Config;
use crate::graph::KnowledgeGraph;
use crate::model::{Node, NodeId, Source};
use crate::rust_paths::{self, Crates};
use crate::tier::ImportanceTier;
use crate::treesitter;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Extensions of the source files that are indexed.
const SOURCE_EXTENSIONS: [&str; 9] = ["rs", "py", "ts", "tsx", "js", "jsx", "go", "java", "cs"];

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

/// Whether a project-relative path names a file that is indexed: one in a
/// supported language, outside dependency and build directories.
fn is_source_path(relative_path: &str) -> bool {
    let extension = Path::new(relative_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    SOURCE_EXTENSIONS.contains(&extension) && !is_dependency_path(relative_path)
}

/// The walk over a project's files: `.gitignore` and similar files are
/// honoured, hidden files are included. Each directory is read in name
/// order, not in the order the file system lists it, which differs
/// between file systems and machines: the order of the files decides the
/// node ids and, between two definitions equally in scope, which one a
/// reference links to.
fn project_walk(base_dir: &Path) -> ignore::WalkBuilder {
    let mut walk = ignore::WalkBuilder::new(base_dir);
    walk.hidden(false).sort_by_file_name(|a, b| a.cmp(b));
    walk
}

/// The project-relative path under which [`bootstrap_code_at`] indexes
/// `path`, if it does: an existing source file in a supported language
/// under `base_dir`, outside dependency and build directories, and not
/// ignored by `.gitignore` or similar files. `path` may be absolute, as
/// the PostToolUse hook passes it, or relative to `base_dir`.
pub fn indexed_source_path(base_dir: &Path, path: &Path) -> Option<String> {
    let relative = path_in(base_dir, path)?;
    let relative_path = normalize_code_path(&relative.to_string_lossy());
    if !is_source_path(&relative_path) {
        return None;
    }
    // Walk only the directories that lead to the file, so that the same
    // ignore rules apply as when the whole project is indexed.
    let target = base_dir.join(&relative);
    let towards_target = target.clone();
    let mut walk = project_walk(base_dir);
    walk.filter_entry(move |entry| towards_target.starts_with(entry.path()));
    let found = walk
        .build()
        .flatten()
        .any(|entry| entry.path() == target && entry.path().is_file());
    found.then_some(relative_path)
}

/// `path` relative to `base_dir`, if it is inside it; a relative `path` is
/// taken as relative to `base_dir`. Symbolic links in the directories are
/// resolved if needed: on macOS, `/tmp/project/a.py` is in
/// `/private/tmp/project`.
fn path_in(base_dir: &Path, path: &Path) -> Option<PathBuf> {
    let path = base_dir.join(path);
    let inside = |relative: &Path| {
        relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    };
    if let Ok(relative) = path.strip_prefix(base_dir)
        && inside(relative)
    {
        return Some(relative.to_path_buf());
    }
    let base_dir = base_dir.canonicalize().ok()?;
    let resolved = path.parent()?.canonicalize().ok()?.join(path.file_name()?);
    let relative = resolved.strip_prefix(&base_dir).ok()?;
    inside(relative).then(|| relative.to_path_buf())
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

impl ParsedCodeFile {
    /// Parse the source code of the file at project-relative `path`.
    fn parse(path: &str, code: &str) -> Self {
        let (entities, references) = treesitter::parse_file(code, path);
        let imports = entities
            .iter()
            .filter(|entity| entity.entity_type == "Import")
            .map(|entity| entity.name.clone())
            .collect();
        ParsedCodeFile {
            path: path.to_string(),
            entities,
            references,
            imports,
        }
    }
}

#[derive(Debug, Clone)]
struct IndexedEntity {
    id: u64,
    name: String,
    node_type: String,
    file: String,
    /// For a Rust method or field, the name of its type (see
    /// [`rust_owner`]).
    owner: Option<String>,
    /// For a Rust field without `pub`, the directory of the files that
    /// can name it besides its own (see [`rust_private_scope`]).
    private_to: Option<String>,
}

/// The name of the type that a Rust method or field belongs to: `Sunk`
/// for a method recorded as `Sunk<'a>::bytes — ...` and for the field
/// `Sunk.bytes`. `None` if no file names that type by a bare name (see
/// [`rust_type_name`]).
/// Where Rust lets the other files of a project name a field without
/// `pub`: in the modules below its own. Below `lib.rs`, `main.rs` and
/// `mod.rs`, and below a crate root of `tests`, `examples`, `benches` or
/// `bin`, are the files of its directory; below `walk.rs`, those of
/// `walk/`. `None` for any other definition, and for a field with `pub`,
/// even `pub(crate)`.
fn rust_private_scope(file: &str, node_type: &str, definition: &str) -> Option<String> {
    if node_type != "Field" || definition.starts_with("pub") {
        return None;
    }
    let (dir, name) = file.rsplit_once('/').unwrap_or(("", file));
    let parent = dir.rsplit('/').next().unwrap_or(dir);
    let root = matches!(name, "lib.rs" | "main.rs" | "mod.rs" | "build.rs")
        || matches!(parent, "tests" | "examples" | "benches" | "bin");
    Some(if root { dir } else { file.strip_suffix(".rs")? }.to_string())
}

/// Whether `file` is in the directory `dir` or below it. Every file is
/// below the project root, "".
fn in_directory(file: &str, dir: &str) -> bool {
    dir.is_empty()
        || file
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn rust_owner(name: &str, node_type: &str, definition: &str) -> Option<String> {
    let owner = match node_type {
        "Method" => {
            let (path, _) = definition.split_once(" — ")?;
            path.strip_suffix(name)?.strip_suffix("::")?
        }
        "Field" => name.split_once('.')?.0,
        _ => return None,
    };
    rust_type_name(owner).map(str::to_string)
}

/// The bare name of a Rust type, as a file names it: `Sunk` for
/// `&'a mut Sunk<'a>`. `None` for a path such as `std::io::Error`, the
/// type of an `impl From<NoError> for std::io::Error`, and for a type
/// parameter such as the `M` of `impl<M: Matcher> Matcher for &M`: no
/// type of the project has that name.
fn rust_type_name(text: &str) -> Option<&str> {
    let mut rest = text.trim();
    loop {
        let stripped = if let Some(after) = rest.strip_prefix('&') {
            after
        } else if rest.starts_with('\'') {
            rest.split_once(' ').map_or("", |(_, after)| after)
        } else if let Some(after) = rest
            .strip_prefix("mut ")
            .or_else(|| rest.strip_prefix("dyn "))
        {
            after
        } else {
            break;
        };
        rest = stripped.trim_start();
    }
    let name = rest.split('<').next().unwrap_or(rest).trim();
    let identifier = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    let mut chars = name.chars();
    let type_parameter =
        chars.next().is_some_and(|c| c.is_ascii_uppercase()) && chars.all(|c| c.is_ascii_digit());
    (identifier && !type_parameter).then_some(name)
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
    let mut parsed_files = Vec::new();
    for entry in project_walk(base_dir).build().flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let relative_path = path.strip_prefix(base_dir).unwrap_or(path);
        let raw_path = relative_path.to_string_lossy().to_string();
        if !is_source_path(&raw_path) {
            continue;
        }
        let Ok(code) = std::fs::read_to_string(path) else {
            continue;
        };
        parsed_files.push(ParsedCodeFile::parse(
            &normalize_code_path(&raw_path),
            &code,
        ));
    }
    parsed_files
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
    let files: HashSet<String> = parsed_files.iter().map(|file| file.path.clone()).collect();
    let file_order = || parsed_files.iter().map(|file| file.path.as_str());
    let packages = package_entry_points(base_dir, file_order(), &files);
    let crates = Crates::read(base_dir, file_order(), &files);

    // Pass 1: every definition, so that references can point anywhere.
    let defs = add_definitions(kg, &parsed_files);
    let project = Project {
        files,
        packages,
        crates,
        defs,
    };

    // Pass 2: resolve references, from the closest scope outwards.
    let import_map = build_import_map(&parsed_files, &project);
    let transitive_import_map = transitive_imports(&import_map);
    let imports_of: HashMap<&str, &[String]> = parsed_files
        .iter()
        .map(|file| (file.path.as_str(), file.imports.as_slice()))
        .collect();
    let parsed_imports = |modules: &HashSet<String>| -> HashMap<String, Vec<String>> {
        modules
            .iter()
            .map(|module| {
                let imports = imports_of.get(module.as_str()).copied().unwrap_or_default();
                (module.clone(), imports.to_vec())
            })
            .collect()
    };
    // Each module once: many files read names through the same modules.
    let mut re_exports: HashMap<String, ReExports> = HashMap::new();
    for parsed_file in &parsed_files {
        let file = parsed_file.path.as_str();
        let file_node_id = add_file_node(kg, file);
        if file_node_id == 0 {
            continue;
        }
        let qualifiers = project.qualifier_modules(parsed_file);
        let lookups = module_lookups(parsed_file, &qualifiers);
        project.load_re_exports(lookups, &mut re_exports, parsed_imports);
        let scope = FileScope {
            imports: import_map.get(file),
            transitive: transitive_import_map.get(file),
            qualifiers: &qualifiers,
            re_exports: &re_exports,
        };
        project.add_reference_edges(kg, parsed_file, file_node_id, &scope);
    }

    let entities = parsed_files.iter().map(|file| file.entities.len()).sum();
    (parsed_files.len(), entities)
}

/// Index one source file again after it changed, the way
/// [`bootstrap_code_at`] indexes it, resolving its references against the
/// rest of the graph. `chartcode reindex` runs this after every edit.
///
/// `file` is the project-relative path that [`indexed_source_path`]
/// returns, and `source` its new content. The file's definitions and its
/// outgoing reference edges are replaced. A definition that is still there
/// keeps its node, so references to it from other files and links from
/// recorded facts stay (see [`KnowledgeGraph::replace_file_nodes`]).
/// References from other files are not resolved again: a name the edit
/// adds is linked from another file once that file is indexed again.
///
/// Returns the number of entities parsed from the file.
pub fn reindex_file(kg: &mut KnowledgeGraph, base_dir: &Path, file: &str, source: &str) -> usize {
    let parsed = ParsedCodeFile::parse(file, source);
    let mut nodes: Vec<Node> = parsed
        .entities
        .iter()
        .map(|entity| code_node(entity, file))
        .collect();
    nodes.push(file_node(file));
    let mut ids = kg.replace_file_nodes(file, nodes);
    let Some(file_node_id) = ids.pop().flatten() else {
        return parsed.entities.len();
    };
    let entity_ids: Vec<NodeId> = ids.into_iter().flatten().collect();

    let project = Project::from_graph(kg, base_dir, file, &entity_ids);
    let imports = project.resolve_imports(file, &parsed.imports);
    let statements = recorded_imports(kg, &imports);
    let statements_of = |file: &str| statements.get(file).map(Vec::as_slice).unwrap_or_default();
    // Files one re-export away, as `transitive_imports` finds them.
    let transitive: HashSet<String> = imports
        .iter()
        .flat_map(|imported| project.resolve_imports(imported, statements_of(imported)))
        .collect();
    let qualifiers = project.qualifier_modules(&parsed);
    let mut re_exports = HashMap::new();
    project.load_re_exports(
        module_lookups(&parsed, &qualifiers),
        &mut re_exports,
        |modules| recorded_imports(kg, modules),
    );
    let scope = FileScope {
        imports: Some(&imports),
        transitive: Some(&transitive),
        qualifiers: &qualifiers,
        re_exports: &re_exports,
    };
    project.add_reference_edges(kg, &parsed, file_node_id, &scope);
    parsed.entities.len()
}

/// What the references of a file are resolved against.
struct Project {
    /// Every indexed source file, by project-relative path.
    files: HashSet<String>,
    /// Entry files of the JavaScript/TypeScript packages, by package name.
    packages: HashMap<String, String>,
    /// The Rust crates of the Cargo packages, which `use` paths walk.
    crates: Crates,
    defs: Definitions,
}

impl Project {
    /// The project as the graph records it: its source files, the
    /// packages and crates they belong to (read from `base_dir`) and its
    /// definitions, with those of `file` in `file_ids` order.
    fn from_graph(kg: &KnowledgeGraph, base_dir: &Path, file: &str, file_ids: &[NodeId]) -> Self {
        // In the order `init` added them, which decides between two
        // packages with the same name, as it does for `init`.
        let mut file_nodes = kg.nodes_by_type("File");
        file_nodes.sort_unstable_by_key(|node| node.id);
        let file_order: Vec<&str> = file_nodes
            .iter()
            .filter_map(|node| match &node.source {
                Source::CodeAnalysis { file } => Some(file.as_str()),
                _ => None,
            })
            .collect();
        let files: HashSet<String> = file_order.iter().map(|path| path.to_string()).collect();
        let packages = package_entry_points(base_dir, file_order.iter().copied(), &files);
        let crates = Crates::read(base_dir, file_order.iter().copied(), &files);
        Project {
            files,
            packages,
            crates,
            defs: Definitions::from_graph(kg, file, file_ids),
        }
    }

    /// The project files that the import statements of `file` load.
    fn resolve_imports(&self, file: &str, imports: &[String]) -> HashSet<String> {
        let mut imported_files = HashSet::new();
        for imp in imports {
            if file.ends_with(".rs")
                && let Some(paths) = rust_paths::use_paths(imp)
            {
                let resolved = paths
                    .iter()
                    .filter_map(|path| self.resolve_use(&path.names, file));
                imported_files.extend(resolved);
                continue;
            }
            // "from models import User" -> "models", "./models" stays as is,
            // and each module of "import a.b as c, d": "a.b" and "d"
            for module_name in imported_modules(imp, file) {
                // Monorepo package names: @trpc/server -> packages/server/src/index.ts
                if let Some(package_file) = self.packages.get(&module_name) {
                    imported_files.insert(package_file.clone());
                }
                if let Some(resolved) = resolve_import(&module_name, file, &self.files) {
                    imported_files.extend(imported_submodules(imp, &resolved, &self.files));
                    imported_files.insert(resolved);
                } else {
                    let submodules =
                        namespace_package_submodules(imp, &module_name, file, &self.files);
                    imported_files.extend(submodules);
                }
            }
        }
        imported_files
    }

    /// The file that the path of a Rust `use` in `file` loads: the module
    /// file it names in its crate or in another crate of the project (see
    /// [`Crates::resolve`]). Other paths, such as `super::models::User`,
    /// load the module named by their first name after `crate`, `self` and
    /// `super`, looked for as a bare module is.
    fn resolve_use(&self, path: &[String], file: &str) -> Option<String> {
        if let Some(module_file) = self.crates.resolve(path, file, &self.files) {
            return Some(module_file);
        }
        if path.len() < 2 {
            return None;
        }
        let module = path
            .iter()
            .find(|name| !matches!(name.as_str(), "crate" | "self" | "super"))?;
        resolve_import(module, file, &self.files)
    }

    /// What the references of the Rust file `parsed_file` can name in
    /// other files (see [`RustScope`]).
    fn rust_scope(&self, parsed_file: &ParsedCodeFile) -> RustScope {
        let file = parsed_file.path.as_str();
        let (mut external, mut internal) = (HashSet::new(), HashSet::new());
        let mut named: HashSet<String> = HashSet::new();
        let paths = parsed_file
            .imports
            .iter()
            .filter_map(|imp| rust_paths::use_paths(imp));
        for path in paths.flatten() {
            // A path leads outside the project if it does not start with
            // `crate`, `self` or `super` and does not lead to a project file.
            let relative = matches!(path.names[0].as_str(), "crate" | "self" | "super");
            let module_file = self.resolve_use(&path.names, file);
            if !relative && module_file.is_none() {
                external.extend(path.binding);
                continue;
            }
            if path.glob {
                // `use a::module::*` names the types of that module, and
                // `use a::Enum::*`, which imports its variants, that enum.
                let last = path.names.last();
                if let Some(enum_name) = last.filter(|name| name.starts_with(char::is_uppercase)) {
                    named.insert(enum_name.clone());
                } else if let Some(module_file) = module_file {
                    named.extend(self.defs.type_names(&module_file).map(str::to_string));
                }
                continue;
            }
            // `use a::Trait as _` imports the trait for its methods only.
            named.extend(path.names.last().cloned());
            internal.extend(path.binding);
        }
        external.retain(|name| !internal.contains(name));
        named.extend(internal);
        for entity in &parsed_file.entities {
            if matches!(entity.entity_type.as_str(), "Struct" | "Enum" | "Trait") {
                named.insert(entity.name.clone());
            }
        }
        for reference in &parsed_file.references {
            if reference.ref_type == treesitter::RefType::UsesType {
                named.insert(reference.target_name.clone());
            }
        }
        named.retain(|name| !external.contains(name));
        RustScope {
            file: file.to_string(),
            external,
            named,
        }
    }

    /// Python: what the import statements of `file` bind to modules (see
    /// [`BoundModules`]), found as [`resolve_import`] finds the modules
    /// that they import. The first binding of a name wins.
    fn bound_modules(&self, file: &str, imports: &[String]) -> BoundModules {
        let mut bound = BoundModules::default();
        // Each module once: a `from` statement names its module for each
        // name that it imports.
        let mut resolved: HashMap<String, Option<String>> = HashMap::new();
        let mut resolve = |module: &str| {
            resolved
                .entry(module.to_string())
                .or_insert_with(|| resolve_import(module, file, &self.files))
                .clone()
        };
        for imp in imports {
            for binding in python_bindings(imp) {
                let PythonBinding { name, module, item } = binding;
                match item {
                    // `import a.b` binds `a`, through which Python reaches
                    // `a.b`: each package on the way is bound.
                    None if name == module => {
                        let mut bound_any = false;
                        let mut prefix = String::new();
                        for part in module.split('.') {
                            if !prefix.is_empty() {
                                prefix.push('.');
                            }
                            prefix.push_str(part);
                            if let Some(module_file) = resolve(&prefix) {
                                bound.files.entry(prefix.clone()).or_insert(module_file);
                                bound_any = true;
                            }
                        }
                        if !bound_any {
                            let root = module.split('.').next().unwrap_or_default();
                            bound.external.insert(root.to_string());
                        }
                    }
                    // `import a.b as x`
                    None => match resolve(&module) {
                        Some(module_file) => {
                            bound.files.entry(name).or_insert(module_file);
                        }
                        None => {
                            bound.external.insert(name);
                        }
                    },
                    // `from pkg import item as name` binds a module if `item`
                    // is a submodule of `pkg`, else something that `pkg`
                    // defines.
                    Some(item) => {
                        let package_file = resolve(&module);
                        let submodule = match &package_file {
                            Some(package_file) => {
                                package_submodule(package_file, &item, &self.files)
                            }
                            // A namespace package, which has no `__init__.py`.
                            None => {
                                let separator = if module.ends_with('.') { "" } else { "." };
                                resolve(&format!("{module}{separator}{item}"))
                            }
                        };
                        match submodule {
                            Some(module_file) => {
                                bound.files.entry(name).or_insert(module_file);
                            }
                            // A relative import names a project module.
                            None if package_file.is_none() && !module.starts_with('.') => {
                                bound.external.insert(name);
                            }
                            None => {}
                        }
                    }
                }
            }
        }
        bound
    }

    /// Python: what the qualifiers of the references of a file name, for
    /// those that name a module (see [`Project::qualified_by`]), by
    /// qualifier as written. Empty in other languages.
    fn qualifier_modules(&self, parsed_file: &ParsedCodeFile) -> HashMap<String, QualifiedBy> {
        let file = parsed_file.path.as_str();
        if !file.ends_with(".py") {
            return HashMap::new();
        }
        let bound = self.bound_modules(file, &parsed_file.imports);
        let qualifiers: HashSet<&str> = parsed_file
            .references
            .iter()
            .filter_map(|reference| reference.qualifier.as_deref())
            .collect();
        qualifiers
            .into_iter()
            .filter_map(|qualifier| {
                Some((qualifier.to_string(), self.qualified_by(qualifier, &bound)?))
            })
            .collect()
    }

    /// What a qualifier names, if it is a module: the project module that
    /// an import binds to it or to the longest dotted prefix of it, then
    /// the submodules that the rest of it names (`mpl.colors` is
    /// `matplotlib/colors.py` after `import matplotlib as mpl`); else
    /// External if an import binds its first name to a module outside the
    /// project. None for a qualifier that is not a module, such as `self`,
    /// `ax`, `get_ax()` or `mpl.rcParams`.
    fn qualified_by(&self, qualifier: &str, bound: &BoundModules) -> Option<QualifiedBy> {
        let names: Vec<&str> = qualifier.split('.').collect();
        for end in (1..=names.len()).rev() {
            if let Some(module_file) = bound.files.get(&names[..end].join(".")) {
                return names[end..]
                    .iter()
                    .try_fold(module_file.clone(), |module_file, name| {
                        package_submodule(&module_file, name, &self.files)
                    })
                    .map(QualifiedBy::Module);
            }
        }
        bound
            .external
            .contains(names[0])
            .then_some(QualifiedBy::External)
    }

    /// What the Python module `module` imports from other project modules
    /// (see [`ReExports`]), read from its import statements `imports`. The
    /// first binding of a name wins.
    fn re_exports(&self, module: &str, imports: &[String]) -> ReExports {
        let mut re_exports = ReExports::default();
        for imp in imports {
            if let Some(source) = python_wildcard_module(imp) {
                re_exports
                    .wildcards
                    .extend(resolve_import(&source, module, &self.files));
                continue;
            }
            let bindings = python_bindings(imp);
            // `import` statements bind modules, not what they define.
            let Some(source) = bindings.first().filter(|binding| binding.item.is_some()) else {
                continue;
            };
            let Some(source_file) = resolve_import(&source.module, module, &self.files) else {
                continue;
            };
            for binding in bindings {
                if let Some(item) = binding.item {
                    re_exports
                        .names
                        .entry(binding.name)
                        .or_insert_with(|| (source_file.clone(), item));
                }
            }
        }
        re_exports
    }

    /// Add to `re_exports` what each Python module on the re-export chains
    /// of `lookups` imports (see [`Project::re_exports`]), for
    /// [`resolve_in_module`] to follow the chains. `lookups` are names read
    /// through modules, as (module file, name), and `statements` gives the
    /// import statements of modules: `init` takes them from the parsed
    /// files, `reindex` from the graph. A module already in `re_exports`
    /// is not read again.
    ///
    /// The modules are read level by level, since where a module gets a
    /// name from is known only once its imports are read. Each module that
    /// a lookup reaches in fewer than [`MAX_RE_EXPORT_DEPTH`] re-exports is
    /// read, also past a module that defines the name: whether that
    /// definition ends the lookup depends on the kinds the reference can
    /// name.
    fn load_re_exports<'a>(
        &self,
        lookups: impl IntoIterator<Item = (&'a str, &'a str)>,
        re_exports: &mut HashMap<String, ReExports>,
        mut statements: impl FnMut(&HashSet<String>) -> HashMap<String, Vec<String>>,
    ) {
        let owned = |(module, name): (&str, &str)| (module.to_string(), name.to_string());
        let mut seen: HashSet<(String, String)> = lookups.into_iter().map(owned).collect();
        let mut level: Vec<(String, String)> = seen.iter().cloned().collect();
        // The modules of the last level are looked in, not read.
        for _ in 0..MAX_RE_EXPORT_DEPTH {
            let unread: HashSet<String> = level
                .iter()
                .map(|(module, _)| module)
                .filter(|module| !re_exports.contains_key(*module))
                .cloned()
                .collect();
            if !unread.is_empty() {
                let mut imports = statements(&unread);
                for module in unread {
                    let module_imports = imports.remove(&module).unwrap_or_default();
                    let module_re_exports = self.re_exports(&module, &module_imports);
                    re_exports.insert(module, module_re_exports);
                }
            }
            level = level
                .iter()
                .flat_map(|(module, name)| re_exports[module].sources_of(name))
                .map(owned)
                .filter(|lookup| seen.insert(lookup.clone()))
                .collect();
            if level.is_empty() {
                break;
            }
        }
    }

    /// Add the reference edges of a parsed file, from its file node: to the
    /// public module-level definitions of the modules it imports with `*`,
    /// and to the definition each reference resolves to (see
    /// [`resolve_reference`], and [`resolve_in_module`] for a Python name
    /// qualified by a module).
    fn add_reference_edges(
        &self,
        kg: &mut KnowledgeGraph,
        parsed_file: &ParsedCodeFile,
        file_node_id: NodeId,
        scope: &FileScope,
    ) {
        let file = parsed_file.path.as_str();
        let Some(language) = treesitter::language_of(file) else {
            return;
        };
        // The names an import makes visible are those a type use can name:
        // in Python, classes, functions and module-level constants.
        let imported_kinds = treesitter::RefType::UsesType.target_kinds(language);
        for imp in &parsed_file.imports {
            let targets = wildcard_import_targets(
                imp,
                file,
                imported_kinds,
                &self.packages,
                &self.files,
                &self.defs,
            );
            for target_id in targets {
                add_reference_edge(kg, file_node_id, target_id, "uses_type", file);
            }
        }
        let rust_scope = file.ends_with(".rs").then(|| self.rust_scope(parsed_file));
        for reference in &parsed_file.references {
            let reach = |idx: usize| match &rust_scope {
                Some(rust_scope) => {
                    rust_scope.reach(reference, &self.defs.entities[idx], &self.defs)
                }
                None => Reach::Yes,
            };
            let name = reference.target_name.as_str();
            let kinds = reference.ref_type.target_kinds(language);
            let qualified = reference
                .qualifier
                .as_deref()
                .map(|qualifier| scope.qualifiers.get(qualifier));
            let target = match qualified {
                // A name on its own, or an attribute of a value such as
                // `self.save()`.
                None | Some(None) => resolve_reference(
                    name,
                    kinds,
                    file,
                    scope.imports,
                    scope.transitive,
                    &reach,
                    &self.defs,
                ),
                Some(Some(QualifiedBy::Module(module))) => {
                    let module_kinds: Vec<&str> = kinds
                        .iter()
                        .copied()
                        .filter(|kind| imported_kinds.contains(kind))
                        .collect();
                    resolve_in_module(name, &module_kinds, module, scope.re_exports, &self.defs)
                }
                // Defined outside the project.
                Some(Some(QualifiedBy::External)) => None,
            };
            if let Some(target_idx) = target {
                let relation = reference.ref_type.relation_type();
                let target_id = self.defs.entities[target_idx].id;
                add_reference_edge(kg, file_node_id, target_id, relation, file);
            }
        }
    }
}

/// Whether a reference can name a definition of another file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reach {
    /// It cannot.
    No,
    /// It can.
    Yes,
    /// It can, and its file names the definition's type: of several
    /// candidates, those are the likelier.
    Named,
}

/// What the references of a Rust file can name in other files.
///
/// A type name can name a definition there, unless the file imports that
/// name from outside the project, as `use serde::de::Error` imports
/// `Error`. A method call only reaches the methods of a type that the
/// file names, and so does a call by path such as `Type::new()`: methods
/// named `as_ref`, `clone` or `is_empty` are too common for their name
/// alone to say which one a call means. A method call cannot reach a free
/// function either, only a function that may be a trait's provided
/// method: one defined in a file that defines a trait. The file need not
/// name that trait, which a call on a `dyn Trait` value does not. A field
/// access reaches any field that Rust lets the file see, those of a type
/// the file names first: a field without `pub` only from the modules
/// below its own (see [`rust_private_scope`]).
struct RustScope {
    /// The file.
    file: String,
    /// The names its `use` declarations bind only to items outside the
    /// project.
    external: HashSet<String>,
    /// The types and traits it names: those it defines or names as a
    /// type, those its `use` declarations import and those of the modules
    /// it imports with `*`, less the `external` ones.
    named: HashSet<String>,
}

impl RustScope {
    /// Whether `reference` can name `entity`, defined in another file.
    fn reach(
        &self,
        reference: &treesitter::CodeReference,
        entity: &IndexedEntity,
        defs: &Definitions,
    ) -> Reach {
        use treesitter::RefType::*;
        if let Some(dir) = &entity.private_to
            && !in_directory(&self.file, dir)
        {
            return Reach::No;
        }
        let named = (entity.owner.as_ref()).is_some_and(|owner| self.named.contains(owner));
        let reaches = match (&reference.ref_type, entity.node_type.as_str()) {
            (UsesType, _) => !self.external.contains(&reference.target_name),
            (_, "Method") => named,
            (MethodCall, kind) => kind == "Function" && defs.defines_trait(&entity.file),
            _ => true,
        };
        match (reaches, named) {
            (false, _) => Reach::No,
            (true, false) => Reach::Yes,
            (true, true) => Reach::Named,
        }
    }
}

/// The names that the import statements of a Python file bind to modules.
#[derive(Default)]
struct BoundModules {
    /// Project module files, by the name bound to them: `u` for `import
    /// app.utils as u`, `app` and `app.utils` for `import app.utils`,
    /// `utils` for `from app import utils`.
    files: HashMap<String, String>,
    /// Names bound to modules outside the project, or to what those
    /// define: `np` for `import numpy as np`, `os` for `import os.path`,
    /// `Image` for `from PIL import Image`.
    external: HashSet<String>,
}

/// What the qualifier of a Python reference names, when it is a module.
#[derive(Debug, PartialEq)]
enum QualifiedBy {
    /// A project module, by file.
    Module(String),
    /// A module outside the project, or something that it defines.
    External,
}

/// The names that the references of a Python file read through a project
/// module, each with the module's file: `(app/utils.py, slugify)` for
/// `u.slugify()` after `import app.utils as u`. `qualifiers` are those of
/// the file (see [`Project::qualifier_modules`]).
fn module_lookups<'a>(
    parsed_file: &'a ParsedCodeFile,
    qualifiers: &'a HashMap<String, QualifiedBy>,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    parsed_file.references.iter().filter_map(|reference| {
        match qualifiers.get(reference.qualifier.as_deref()?)? {
            QualifiedBy::Module(module) => Some((module.as_str(), reference.target_name.as_str())),
            QualifiedBy::External => None,
        }
    })
}

/// Where a Python module gets the names that it imports from other project
/// modules, which `alias.name` finds in it as well as its own definitions.
#[derive(Default)]
struct ReExports {
    /// The names that `from x import a as name` binds, each with the file
    /// of `x` and the name `a` there.
    names: HashMap<String, (String, String)>,
    /// The files of the modules that `from x import *` imports.
    wildcards: Vec<String>,
}

impl ReExports {
    /// Where to look for `name` next, as (module file, name there), when
    /// the module does not define it: the module that `from x import a as
    /// name` imports it from, with `a`; else, for a public name, each
    /// module imported with `*`, in order, since `*` imports public names
    /// only.
    fn sources_of<'a>(&'a self, name: &'a str) -> Vec<(&'a str, &'a str)> {
        match self.names.get(name) {
            Some((file, item)) => vec![(file.as_str(), item.as_str())],
            None if !name.starts_with('_') => self
                .wildcards
                .iter()
                .map(|file| (file.as_str(), name))
                .collect(),
            None => Vec::new(),
        }
    }
}

/// What the references of one source file can name, besides the file's
/// own definitions: the scopes of [`resolve_reference`] and
/// [`resolve_in_module`].
struct FileScope<'a> {
    /// The project files that the file imports.
    imports: Option<&'a HashSet<String>>,
    /// The files that those re-export from: the files they import.
    transitive: Option<&'a HashSet<String>>,
    /// Python: the qualifiers of the file's references that name a module
    /// (see [`Project::qualifier_modules`]).
    qualifiers: &'a HashMap<String, QualifiedBy>,
    /// Python: what each module on the re-export chains of the names read
    /// through those modules imports from other modules, by module file
    /// (see [`Project::load_re_exports`]).
    re_exports: &'a HashMap<String, ReExports>,
}

/// Definitions added to the graph, indexed for reference resolution.
#[derive(Default)]
struct Definitions {
    entities: Vec<IndexedEntity>,
    /// File path -> indexes into `entities`.
    by_file: HashMap<String, Vec<usize>>,
    /// Full and short name -> indexes into `entities`.
    by_lookup: HashMap<String, Vec<usize>>,
}

impl Definitions {
    /// The code definitions in the graph, in the order [`add_definitions`]
    /// indexes them, except that those of `file` come last, in `file_ids`
    /// order: only their order among themselves matters for the references
    /// of `file`.
    fn from_graph(kg: &KnowledgeGraph, file: &str, file_ids: &[NodeId]) -> Self {
        let mut others: Vec<(&Node, &str)> = kg
            .all_nodes()
            .filter_map(|node| match &node.source {
                Source::CodeAnalysis { file: path } if path != file => Some((node, path.as_str())),
                _ => None,
            })
            .collect();
        others.sort_unstable_by_key(|(node, _)| node.id);
        let in_file = file_ids.iter().filter_map(|&id| kg.get_node(id));

        let mut defs = Definitions::default();
        for (node, path) in others.into_iter().chain(in_file.map(|node| (node, file))) {
            defs.add(node.id, &node.name, &node.node_type, &node.definition, path);
        }
        defs
    }

    /// Index a definition under its full and short name. Imports and file
    /// nodes are not candidates for reference resolution.
    fn add(&mut self, id: NodeId, name: &str, node_type: &str, definition: &str, file: &str) {
        if node_type == "Import" || node_type == "File" {
            return;
        }
        let candidate_idx = self.entities.len();
        let rust = file.ends_with(".rs");
        let owner = rust
            .then(|| rust_owner(name, node_type, definition))
            .flatten();
        let private_to = (rust.then(|| rust_private_scope(file, node_type, definition))).flatten();
        self.entities.push(IndexedEntity {
            id,
            name: name.to_string(),
            node_type: node_type.to_string(),
            file: file.to_string(),
            owner,
            private_to,
        });
        self.by_file
            .entry(file.to_string())
            .or_default()
            .push(candidate_idx);
        for key in entity_lookup_keys(name) {
            insert_lookup_index(&mut self.by_lookup, key, candidate_idx);
        }
    }

    /// Where the kind of definition `idx` comes in `kinds`, if it is one
    /// of them.
    fn kind_rank(&self, idx: usize, kinds: &[&str]) -> Option<usize> {
        let node_type = self.entities[idx].node_type.as_str();
        kinds.iter().position(|kind| *kind == node_type)
    }

    /// What a scope makes of a name: of `candidates`, those that
    /// `in_scope` accepts, the first of the kind that comes first in
    /// `kinds`, and whether it is the only one of that kind. `None` if the
    /// scope has no candidate.
    fn find(
        &self,
        candidates: &[usize],
        kinds: &[&str],
        in_scope: impl Fn(usize) -> bool,
    ) -> Option<(usize, bool)> {
        let ranked: Vec<(usize, usize)> = candidates
            .iter()
            .copied()
            .filter(|&idx| in_scope(idx))
            .filter_map(|idx| Some((self.kind_rank(idx, kinds)?, idx)))
            .collect();
        let best = ranked.iter().map(|&(rank, _)| rank).min()?;
        let mut likeliest = ranked
            .iter()
            .filter(|&&(rank, _)| rank == best)
            .map(|&(_, idx)| idx);
        let first = likeliest.next()?;
        Some((first, likeliest.next().is_none()))
    }

    /// Whether `file` defines a trait.
    fn defines_trait(&self, file: &str) -> bool {
        let indexes = self.by_file.get(file).map_or(&[][..], Vec::as_slice);
        indexes
            .iter()
            .any(|&idx| self.entities[idx].node_type == "Trait")
    }

    /// The names of the structs, enums and traits that `file` defines.
    fn type_names(&self, file: &str) -> impl Iterator<Item = &str> {
        let indexes = self.by_file.get(file).map_or(&[][..], Vec::as_slice);
        indexes.iter().filter_map(|&idx| {
            let entity = &self.entities[idx];
            matches!(entity.node_type.as_str(), "Struct" | "Enum" | "Trait")
                .then_some(entity.name.as_str())
        })
    }

    /// The first of `candidates`, if they are all the same definition and
    /// it is of one of `kinds`: the name is defined exactly once in the
    /// project, as something the reference can name. Definitions of other
    /// kinds count too: a name that the project gives to several things is
    /// a common name, which libraries are likely to use as well.
    fn unique(&self, candidates: &[usize], kinds: &[&str]) -> Option<usize> {
        let first = *candidates.first()?;
        let id = self.entities[first].id;
        let defined_once = candidates.iter().all(|&idx| self.entities[idx].id == id);
        (defined_once && self.kind_rank(first, kinds).is_some()).then_some(first)
    }
}

/// Add every parsed entity as a node. Imports become nodes too, but are not
/// candidates for reference resolution.
fn add_definitions(kg: &mut KnowledgeGraph, parsed_files: &[ParsedCodeFile]) -> Definitions {
    let mut defs = Definitions::default();
    for parsed_file in parsed_files {
        let file = parsed_file.path.as_str();
        for entity in &parsed_file.entities {
            if let Ok(node_id) = kg.add_node(code_node(entity, file)) {
                let (name, kind) = (&entity.name, &entity.entity_type);
                defs.add(node_id, name, kind, &entity.definition, file);
            }
        }
    }
    defs
}

/// The node for a definition parsed from the source file at `path`.
fn code_node(entity: &treesitter::CodeEntity, path: &str) -> Node {
    let mut node = Node::new(
        0,
        entity.name.clone(),
        entity.entity_type.clone(),
        entity.definition.clone(),
        1.0,
        Source::CodeAnalysis {
            file: path.to_string(),
        },
    );
    node.tier = ImportanceTier::Minor;
    node
}

/// The node that stands for the source file at `path`.
fn file_node(path: &str) -> Node {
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
    node
}

/// Add the node that stands for a source file. Returns its id, or 0.
fn add_file_node(kg: &mut KnowledgeGraph, path: &str) -> u64 {
    kg.add_node(file_node(path)).unwrap_or(0)
}

/// The import statements the graph records for each of `files`.
fn recorded_imports(kg: &KnowledgeGraph, files: &HashSet<String>) -> HashMap<String, Vec<String>> {
    let mut imports: HashMap<String, Vec<String>> = HashMap::new();
    for node in kg.nodes_by_type("Import") {
        if let Source::CodeAnalysis { file } = &node.source
            && files.contains(file)
        {
            imports
                .entry(file.clone())
                .or_default()
                .push(node.name.clone());
        }
    }
    imports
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
///    one definition there, of whatever kind.
///
/// Only definitions of one of `kinds`, the kinds the reference can name
/// (see [`treesitter::RefType::target_kinds`]), are candidates, in every
/// scope, and outside the file only those that `reach` does not rule out;
/// if some of a scope's candidates are [`Reach::Named`], only those. The
/// first scope that has a candidate decides. Within it, the kind that
/// comes first in `kinds` wins, and of several of that kind, the first in
/// path order. The imports of a Rust file are the exception: if they
/// define the name more than once with that kind, such as two imported
/// modules that both define `fn new`, the reference stays unlinked.
fn resolve_reference(
    target_name: &str,
    kinds: &[&str],
    file: &str,
    imports: Option<&HashSet<String>>,
    transitive_imports: Option<&HashSet<String>>,
    reach: &dyn Fn(usize) -> Reach,
    defs: &Definitions,
) -> Option<usize> {
    let candidates = defs.by_lookup.get(target_name)?;
    let defined_in = |files: Option<&HashSet<String>>| {
        let files = files?;
        let in_files = |idx: usize| files.contains(&defs.entities[idx].file);
        (defs.find(candidates, kinds, |idx| {
            in_files(idx) && reach(idx) == Reach::Named
        }))
        .or_else(|| {
            defs.find(candidates, kinds, |idx| {
                in_files(idx) && reach(idx) != Reach::No
            })
        })
    };
    let first = |(first, _only)| Some(first);
    let closest = defs
        .find(candidates, kinds, |idx| defs.entities[idx].file == file)
        .map(first)
        .or_else(|| {
            let (first, only) = defined_in(imports)?;
            Some((only || !file.ends_with(".rs")).then_some(first))
        })
        .or_else(|| defined_in(transitive_imports).map(first));
    match closest {
        Some(found) => found,
        None if target_name.len() >= 4 => defs
            .unique(candidates, kinds)
            .filter(|&idx| reach(idx) != Reach::No),
        None => None,
    }
}

/// How many re-exports [`resolve_in_module`] follows a name through, at
/// most. `httpx.MockTransport` takes two: `httpx/__init__.py` imports `*`
/// from `httpx/_transports/__init__.py`, which imports `*` from
/// `httpx/_transports/mock.py`. No name in httpx, matplotlib or torch
/// takes more than two.
const MAX_RE_EXPORT_DEPTH: usize = 8;

/// The definition that a Python name qualified by a module names: `slugify`
/// in `u.slugify()`, where `import app.utils as u` binds `u` to the module
/// file `app/utils.py`. It is the module's own definition of the name, else
/// the definition in the module that the module imports the name from, and
/// so on along the chain of re-exports (see [`ReExports::sources_of`]), up
/// to [`MAX_RE_EXPORT_DEPTH`] re-exports away. `re_exports` holds what the
/// modules on the chain import (see [`Project::load_re_exports`]).
///
/// The chains are followed depth first, in the order of the import
/// statements, so that the first binding of a name wins at every level,
/// as in [`Project::re_exports`]. A module is looked in once for each
/// name, which stops cycles such as two modules that import `*` from each
/// other.
///
/// If no module on the chain defines the name, there is no definition:
/// the name is then defined by a compiled extension, such as `torch.float32`,
/// or set at run time, and a definition of the same name elsewhere in the
/// project is more often another one. `kinds` are the kinds of
/// module-level definition the reference can name.
fn resolve_in_module<'a>(
    target_name: &'a str,
    kinds: &[&str],
    module: &'a str,
    re_exports: &'a HashMap<String, ReExports>,
    defs: &Definitions,
) -> Option<usize> {
    let defined_in = |name: &str, file: &str| {
        let candidates = defs.by_lookup.get(name)?;
        let in_file = |idx: usize| defs.entities[idx].file == file;
        defs.find(candidates, kinds, in_file)
            .map(|(first, _only)| first)
    };
    let mut visited: HashSet<(&str, &str)> = HashSet::new();
    let mut stack = vec![(module, target_name, 0)];
    while let Some((module, name, depth)) = stack.pop() {
        if !visited.insert((module, name)) {
            continue;
        }
        if let Some(found) = defined_in(name, module) {
            return Some(found);
        }
        if depth == MAX_RE_EXPORT_DEPTH {
            continue;
        }
        // `Project::load_re_exports` reads every module a lookup reaches.
        debug_assert!(re_exports.contains_key(module), "{module} not read");
        let Some(module_re_exports) = re_exports.get(module) else {
            continue;
        };
        // Last first, so that the first source is looked in first.
        let sources = module_re_exports.sources_of(name).into_iter().rev();
        stack.extend(sources.map(|(source, name)| (source, name, depth + 1)));
    }
    None
}

/// Definitions that a Python `from module import *` makes visible in a
/// file: the public (not `_`-prefixed) definitions of the imported file
/// that are of one of `kinds`. Not methods or class attributes, which are
/// reached through their class.
fn wildcard_import_targets(
    import_text: &str,
    file: &str,
    kinds: &[&str],
    package_map: &HashMap<String, String>,
    all_files: &HashSet<String>,
    defs: &Definitions,
) -> Vec<u64> {
    // Not JS/TS `import * as ns from '...'`: a namespace import, whose uses
    // are resolved as ordinary references.
    let Some(module_name) = python_wildcard_module(import_text) else {
        return Vec::new();
    };
    let Some(source_file) = package_map
        .get(&module_name)
        .cloned()
        .or_else(|| resolve_import(&module_name, file, all_files))
    else {
        return Vec::new();
    };
    defs.by_file
        .get(&source_file)
        .into_iter()
        .flatten()
        .map(|&idx| &defs.entities[idx])
        .filter(|entity| {
            kinds.contains(&entity.node_type.as_str()) && !entity.name.starts_with('_')
        })
        .map(|entity| entity.id)
        .collect()
}

/// For each file, the project files its imports resolve to.
fn build_import_map(
    parsed_files: &[ParsedCodeFile],
    project: &Project,
) -> HashMap<String, HashSet<String>> {
    let mut import_map = HashMap::new();
    for parsed_file in parsed_files {
        let imported_files = project.resolve_imports(&parsed_file.path, &parsed_file.imports);
        if !imported_files.is_empty() {
            import_map.insert(parsed_file.path.clone(), imported_files);
        }
    }
    import_map
}

/// The submodule `name` of the Python package whose `__init__.py` is
/// `package_file`: `pkg/name.py` or `pkg/name/__init__.py` for
/// `pkg/__init__.py`. None if `package_file` is a module, which has no
/// submodules.
fn package_submodule(
    package_file: &str,
    name: &str,
    all_files: &HashSet<String>,
) -> Option<String> {
    let package_dir = match package_file {
        "__init__.py" => String::new(),
        _ => format!("{}/", package_file.strip_suffix("/__init__.py")?),
    };
    [
        format!("{package_dir}{name}.py"),
        format!("{package_dir}{name}/__init__.py"),
    ]
    .into_iter()
    .find(|candidate| all_files.contains(candidate))
}

/// Submodules named in `from package import a, b` when `package` resolved
/// to its `__init__.py` or `index` file: `from rest_framework import
/// serializers` also imports `rest_framework/serializers.py`.
///
/// A submodule is in the package's directory, which can be the project
/// root: `a` is `package/a.py` or `package/a/__init__.py`, where `from .a
/// import ...` in `__init__.py` would find it. If neither file is there,
/// `a` is a name that `__init__.py` defines, such as a function, and no
/// file is looked for elsewhere: an `a.py` in another directory is
/// another module.
fn imported_submodules(
    import_text: &str,
    package_file: &str,
    all_files: &HashSet<String>,
) -> Vec<String> {
    let is_package_index = ["__init__.py", "index.ts", "index.js"]
        .iter()
        .any(|index| package_file.ends_with(index));
    if !is_package_index {
        return Vec::new();
    }
    let package_dir = Path::new(package_file)
        .parent()
        .map(|dir| normalize_code_path(&dir.to_string_lossy()))
        .unwrap_or_default();
    imported_module_names(import_text)
        .into_iter()
        .filter_map(|name| resolve_relative_import(&format!(".{name}"), &package_dir, all_files))
        .collect()
}

/// Submodules named in a Python `from . import a, b`, `from .. import a`
/// or `from .sub import a` in `file` when the package, `module_name`,
/// resolved to no file: it can be a namespace package, a directory without
/// `__init__.py`. In the distutils that setuptools vendors, `from . import
/// base` in `compilers/C/unix.py` imports `compilers/C/base.py`.
///
/// Each name is looked up as the relative module it is, such as `.a`,
/// `..a` or `.sub.a`, which names one place.
fn namespace_package_submodules(
    import_text: &str,
    module_name: &str,
    file: &str,
    all_files: &HashSet<String>,
) -> Vec<String> {
    if !file.ends_with(".py") || !module_name.starts_with('.') {
        return Vec::new();
    }
    let current_dir = Path::new(file)
        .parent()
        .map(|dir| normalize_code_path(&dir.to_string_lossy()))
        .unwrap_or_default();
    // `.` and `..` already end with the dot before a name, `.sub` does not.
    let separator = if module_name.ends_with('.') { "" } else { "." };
    imported_module_names(import_text)
        .into_iter()
        .filter_map(|name| {
            let submodule = format!("{module_name}{separator}{name}");
            resolve_relative_import(&submodule, &current_dir, all_files)
        })
        .collect()
}

/// The names in a `from package import a, b` statement that can be
/// modules: those that start with a lowercase letter, since capitalized
/// names are classes. Only the first line of the statement is read.
fn imported_module_names(import_text: &str) -> Vec<&str> {
    let first_line = import_text.lines().next().unwrap_or("");
    if !first_line.contains(" import ") || first_line.starts_with("import ") {
        return Vec::new();
    }
    let names = first_line.split(" import ").last().unwrap_or("");
    names
        .split(',')
        .map(|part| {
            part.split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches('(')
                .trim()
        })
        .filter(|name| name.chars().next().is_some_and(|c| c.is_lowercase()))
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
/// `package.json` files in the directories of `files`, in order.
fn package_entry_points<'a>(
    base_dir: &Path,
    files: impl IntoIterator<Item = &'a str>,
    all_files: &HashSet<String>,
) -> HashMap<String, String> {
    let mut entry_points = HashMap::new();
    let mut checked_dirs: HashSet<String> = HashSet::new();
    for file in files {
        let mut dir = Path::new(file).parent();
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

/// The modules that an import statement in `file` loads, as written. A
/// Python `import` can load several, each with an alias that is not part
/// of the module's name: `import a.b as c, d` loads `a.b` and `d`. Other
/// statements load the one module that [`extract_module_from_import`]
/// finds.
fn imported_modules(import_text: &str, file: &str) -> Vec<String> {
    if file.ends_with(".py")
        && let Some(bindings) = python_import_bindings(import_text)
    {
        return bindings.into_iter().map(|(_, module)| module).collect();
    }
    vec![extract_module_from_import(import_text)]
}

/// The modules that a Python `import` statement loads, as written, each
/// after the name it binds to the module: `import a.b as c, d` binds `c`
/// to `a.b` and `d` to `d`. None if the statement is not an `import`.
fn python_import_bindings(import_text: &str) -> Option<Vec<(String, String)>> {
    let modules = import_text.strip_prefix("import")?;
    // A backslash at the end of a line continues the statement.
    let bindings = modules
        .replace('\\', " ")
        .split(',')
        .filter_map(|module| {
            // The module before `as`, its name after. Python also takes
            // `a . b` for `a.b`.
            let mut words = module.split_whitespace();
            let module: String = words.by_ref().take_while(|&word| word != "as").collect();
            let name = words.next().map_or_else(|| module.clone(), String::from);
            (!module.is_empty()).then_some((name, module))
        })
        .collect();
    Some(bindings)
}

/// A name that a Python import statement binds.
#[derive(Debug, PartialEq)]
struct PythonBinding {
    /// The name in the importing file: `x` for `import a.b as x` and `from
    /// a import b as x`, `a.b` for `import a.b`.
    name: String,
    /// The module imported, as written: `a.b` for `import a.b as x`, `a`
    /// for `from a import b`, `..a` for `from ..a import b`.
    module: String,
    /// What a `from` statement imports from `module`: `b` for `from a
    /// import b as x`. A submodule of `module`, or something it defines.
    item: Option<String>,
}

/// The names that a Python import statement binds: `import a.b as x, c`
/// binds `x` to `a.b` and `c` to `c`, `from pkg import mod as m, f` binds
/// `m` to `mod` from `pkg` and `f` to `f` from `pkg`. Not the names that
/// `from pkg import *` binds (see [`python_wildcard_module`]).
fn python_bindings(import_text: &str) -> Vec<PythonBinding> {
    if let Some(bindings) = python_import_bindings(import_text) {
        return bindings
            .into_iter()
            .map(|(name, module)| PythonBinding {
                name,
                module,
                item: None,
            })
            .collect();
    }
    // One line, without comments, line continuations and parentheses.
    let statement = import_text
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ")
        .replace(['\\', '(', ')'], " ");
    let Some((module, names)) = statement
        .strip_prefix("from")
        .and_then(|rest| rest.split_once(" import "))
    else {
        return Vec::new();
    };
    let module: String = module.split_whitespace().collect();
    names
        .split(',')
        .filter_map(|part| {
            let mut words = part.split_whitespace();
            let item = words.next().filter(|&word| word != "*")?;
            let name = match words.next() {
                Some("as") => words.next()?,
                _ => item,
            };
            Some(PythonBinding {
                name: name.to_string(),
                module: module.clone(),
                item: Some(item.to_string()),
            })
        })
        .collect()
}

/// The module that a Python `from module import *` imports, as written.
fn python_wildcard_module(import_text: &str) -> Option<String> {
    let first_line = import_text.lines().next().unwrap_or("");
    (first_line.starts_with("from ") && first_line.contains("import *"))
        .then(|| extract_module_from_import(import_text))
}

/// The module an import statement loads, as written:
///
/// - Python: `from models import User` -> `models`
/// - JS/TS: `import { User } from './models'` -> `./models`, also when the
///   statement spans several lines
///
/// A Python `import`, which can load several modules, is read by
/// [`imported_modules`] instead, and a Rust `use` declaration by
/// [`rust_paths::use_paths`].
fn extract_module_from_import(import_text: &str) -> String {
    let text = import_text.lines().next().unwrap_or("").trim();

    if let Some(module) = text.strip_prefix("from ")
        && let Some(idx) = module.find(" import")
    {
        return module[..idx].trim().to_string();
    }

    if let Some(source) = js_module_source(import_text) {
        return source;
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

/// The top-level modules of the Python standard library: the public names
/// in `sys.stdlib_module_names` of Python 3.12, `__future__`, the modules
/// that 3.12 removed and those that 3.14 added.
const PYTHON_STANDARD_LIBRARY: &str = "
    __future__ abc aifc annotationlib antigravity argparse array ast asynchat asyncio
    asyncore atexit audioop base64 bdb binascii bisect builtins bz2 calendar cgi cgitb chunk
    cmath cmd code codecs codeop collections colorsys compileall compression concurrent
    configparser contextlib contextvars copy copyreg cProfile crypt csv ctypes curses
    dataclasses datetime dbm decimal difflib dis distutils doctest email encodings ensurepip
    enum errno faulthandler fcntl filecmp fileinput fnmatch fractions ftplib functools gc
    genericpath getopt getpass gettext glob graphlib grp gzip hashlib heapq hmac html http
    idlelib imaplib imghdr imp importlib inspect io ipaddress itertools json keyword lib2to3
    linecache locale logging lzma mailbox mailcap marshal math mimetypes mmap modulefinder
    msilib msvcrt multiprocessing netrc nis nntplib nt ntpath nturl2path numbers opcode
    operator optparse os ossaudiodev pathlib pdb pickle pickletools pipes pkgutil platform
    plistlib poplib posix posixpath pprint profile pstats pty pwd py_compile pyclbr pydoc
    pydoc_data pyexpat queue quopri random re readline reprlib resource rlcompleter runpy
    sched secrets select selectors shelve shlex shutil signal site smtpd smtplib sndhdr
    socket socketserver spwd sqlite3 sre_compile sre_constants sre_parse ssl stat statistics
    string stringprep struct subprocess sunau symtable sys sysconfig syslog tabnanny tarfile
    telnetlib tempfile termios textwrap this threading time timeit tkinter token tokenize
    tomllib trace traceback tracemalloc tty turtle turtledemo types typing unicodedata
    unittest urllib uu uuid venv warnings wave weakref webbrowser winreg winsound wsgiref
    xdrlib xml xmlrpc zipapp zipfile zipimport zlib zoneinfo
";

/// The project file that an import of `module_name` in `file` loads: the
/// one [`resolve_import_to_file`] finds, unless the file is Python and the
/// module belongs to the standard library.
///
/// `import logging` loads the standard library's `logging`, not a
/// project's `app/utils/logging.py`, which Python imports as
/// `app.utils.logging`. Taking that file would put its definitions in
/// scope for every reference of the importing file: a call to
/// `"{}".format(x)` would link to its `Formatter.format`. Only a module
/// at the project root comes before the standard library, as it does on
/// `sys.path` when Python runs from there.
fn resolve_import(module_name: &str, file: &str, all_files: &HashSet<String>) -> Option<String> {
    let top_level_module = module_name.split('.').next().unwrap_or_default();
    let is_standard_library = file.ends_with(".py")
        && PYTHON_STANDARD_LIBRARY
            .split_whitespace()
            .any(|module| module == top_level_module);
    if !is_standard_library {
        return resolve_import_to_file(module_name, file, all_files);
    }
    let path = module_name.replace('.', "/");
    [format!("{path}.py"), format!("{path}/__init__.py")]
        .into_iter()
        .find(|root_module| all_files.contains(root_module))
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

    // Relative import: ./models, ../utils, .models, ..models
    if module_name.starts_with('.') {
        return resolve_relative_import(module_name, &current_dir, all_files);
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

    // Project-wide search: the files whose path ends with the module path.
    closest_module_file(&module_path, &current_dir, all_files)
}

/// The file that a relative import loads: the module at a path from
/// `current_dir`, the directory of the importing file.
///
/// The path is read with POSIX semantics (see [`relative_import_steps`]):
/// from `src/sub`, `../utils` is `src/utils` and `../../utils` is `utils`.
/// It is tried as written, since Node, Deno and Bun load `./legacy.js`
/// and `./router.ts` as they are; then as the TypeScript source of a
/// JavaScript file (see [`typescript_sources`]); then as a module file
/// with each extension; then as a directory with an index file. A path
/// that ends at a directory, such as `..` or the `.` of Python's
/// `from . import x`, is tried only as a directory.
///
/// Unlike a bare module, a relative import is not looked for anywhere else
/// in the project: it names one place, and a file with the same name
/// elsewhere is another module. `None` if no indexed file is there, or if
/// the path climbs above the project root.
fn resolve_relative_import(
    module_name: &str,
    current_dir: &str,
    all_files: &HashSet<String>,
) -> Option<String> {
    let steps = relative_import_steps(module_name);
    let mut dirs: Vec<&str> = current_dir
        .split('/')
        .filter(|dir| !dir.is_empty())
        .collect();
    for &step in &steps {
        match step {
            "" | "." => {}
            ".." => {
                dirs.pop()?;
            }
            name => dirs.push(name),
        }
    }
    let path = dirs.join("/");
    let names_directory = matches!(steps.last(), None | Some(&("" | "." | "..")));

    let extensions = [
        ".py", ".ts", ".tsx", ".js", ".jsx", ".rs", ".go", ".java", ".cs",
    ];
    let module_files = std::iter::once(path.clone())
        .chain(typescript_sources(&path))
        .chain(extensions.iter().map(|ext| format!("{path}{ext}")))
        .filter(|_| !names_directory);
    let index_files = ["index.ts", "index.js", "index.tsx", "__init__.py", "mod.rs"]
        .iter()
        .map(|index| {
            if path.is_empty() {
                index.to_string()
            } else {
                format!("{path}/{index}")
            }
        });
    module_files
        .chain(index_files)
        .find(|candidate| all_files.contains(candidate))
}

/// The TypeScript files that compile to the JavaScript file at `path`,
/// in the order TypeScript looks for them: `x.ts` and `x.tsx` for `x.js`,
/// and `x.tsx` for `x.jsx`, which a `.tsx` file compiles to when its JSX
/// is kept. An ES module names the file it imports as it will be at run
/// time, so `import { db } from './db.js'` loads db.ts.
fn typescript_sources(path: &str) -> Vec<String> {
    let (stem, sources): (&str, &[&str]) = if let Some(stem) = path.strip_suffix(".js") {
        (stem, &[".ts", ".tsx"])
    } else if let Some(stem) = path.strip_suffix(".jsx") {
        (stem, &[".tsx"])
    } else {
        return Vec::new();
    };
    sources.iter().map(|ext| format!("{stem}{ext}")).collect()
}

/// The steps of the path that a relative import names: directory names,
/// `.` for the directory itself and `..` for the one above it.
///
/// - JavaScript and TypeScript: the specifier is a path already, so
///   `../../lib/utils` is `..`, `..`, `lib`, `utils`.
/// - Python: the first leading dot is the package of the importing file,
///   each further dot the package above it, and the dots after the name
///   separate packages: `..models` is `..`, `models`, `.sub.models` is
///   `sub`, `models`, and `.` has no steps.
fn relative_import_steps(module_name: &str) -> Vec<&str> {
    if module_name.contains('/') {
        return module_name.split('/').collect();
    }
    let module = module_name.trim_start_matches('.');
    let dots = module_name.len() - module.len();
    let mut steps = vec![".."; dots.saturating_sub(1)];
    steps.extend(module.split('.').filter(|name| !name.is_empty()));
    steps
}

/// Endings of the files that the project-wide search of
/// [`resolve_import_to_file`] accepts after a module path: a module file,
/// or the index file of a package directory.
const MODULE_FILE_ENDINGS: [&str; 8] = [
    ".py",
    ".ts",
    ".tsx",
    ".rs",
    "/__init__.py",
    "/index.ts",
    "/index.js",
    "/mod.rs",
];

/// The project file that names the module at `module_path` (see
/// [`names_module`]), closest to the directory `from_dir`.
///
/// Several files can match, such as two `utils.py`. The one that shares
/// the most leading directories with `from_dir` wins, then the one in the
/// fewest directories, then the first in path order. The pick does not
/// depend on the iteration order of `all_files`, so indexing the same
/// code twice gives the same graph.
fn closest_module_file(
    module_path: &str,
    from_dir: &str,
    all_files: &HashSet<String>,
) -> Option<String> {
    all_files
        .iter()
        .filter(|file| names_module(file, module_path))
        .min_by_key(|file| {
            (
                Reverse(shared_dirs(from_dir, file)),
                file.matches('/').count(),
                file.as_str(),
            )
        })
        .cloned()
}

/// Whether `file` ends with `module_path` and one of
/// [`MODULE_FILE_ENDINGS`], with the module path starting at a path
/// component: `utils` names `utils.py`, `lib/utils.py` and
/// `utils/__init__.py`, but not `string_utils.py`.
fn names_module(file: &str, module_path: &str) -> bool {
    MODULE_FILE_ENDINGS.iter().any(|ending| {
        file.strip_suffix(ending)
            .and_then(|rest| rest.strip_suffix(module_path))
            .is_some_and(|before| before.is_empty() || before.ends_with('/'))
    })
}

/// The number of leading directories that the directory `dir` and the
/// directory of `file` have in common.
fn shared_dirs(dir: &str, file: &str) -> usize {
    let file_dir = file.rsplit_once('/').map_or("", |(file_dir, _)| file_dir);
    dir.split('/')
        .zip(file_dir.split('/'))
        .take_while(|(a, b)| !a.is_empty() && a == b)
        .count()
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
            ("import { User } from './models';", "./models"),
            (
                "import {\n  initTRPC,\n  TRPCError,\n} from \"@trpc/server\";",
                "@trpc/server",
            ),
            ("import Default from 'module'", "module"),
            ("export { User } from './models'", "./models"),
        ];
        for (import, module) in cases {
            assert_eq!(extract_module_from_import(import), module, "{import}");
        }
    }

    #[test]
    fn test_imported_modules_reads_each_module_of_a_python_import() {
        let cases: [(&str, &[&str]); 6] = [
            ("import app.utils", &["app.utils"]),
            ("import app.utils as u", &["app.utils"]),
            ("import os, app.utils", &["os", "app.utils"]),
            (
                "import torch.nn as nn, torch.nn.functional as F",
                &["torch.nn", "torch.nn.functional"],
            ),
            // A backslash continues the statement on the next line, and a
            // module path can have spaces around its dots.
            ("import os, \\\n    app.utils as u", &["os", "app.utils"]),
            ("import app . utils as u", &["app.utils"]),
        ];
        for (import, modules) in cases {
            assert_eq!(imported_modules(import, "app/main.py"), modules, "{import}");
        }

        // Other statements load one module, with an alias or not.
        let cases = [
            (
                "from app.utils import slugify as slug, title",
                "app/main.py",
                "app.utils",
            ),
            (
                "import * as utils from './utils';",
                "src/main.ts",
                "./utils",
            ),
            (
                "import { slugify as slug } from './utils';",
                "src/main.ts",
                "./utils",
            ),
        ];
        for (import, file, module) in cases {
            assert_eq!(imported_modules(import, file), [module], "{import}");
        }
    }

    #[test]
    fn test_python_bindings_name_what_each_import_binds() {
        type Binding<'a> = (&'a str, &'a str, Option<&'a str>);
        let cases: [(&str, &[Binding]); 8] = [
            ("import app.utils", &[("app.utils", "app.utils", None)]),
            (
                "import lib.text as t, app.utils as u, os",
                &[
                    ("t", "lib.text", None),
                    ("u", "app.utils", None),
                    ("os", "os", None),
                ],
            ),
            (
                "from matplotlib import pyplot as plt, colors",
                &[
                    ("plt", "matplotlib", Some("pyplot")),
                    ("colors", "matplotlib", Some("colors")),
                ],
            ),
            ("from . import utils", &[("utils", ".", Some("utils"))]),
            (
                "from ..core import utils",
                &[("utils", "..core", Some("utils"))],
            ),
            // Comments, parentheses and line continuations.
            (
                "from app import (  # the helpers\n    utils as u,\n    text,\n)",
                &[("u", "app", Some("utils")), ("text", "app", Some("text"))],
            ),
            (
                "from app \\\n    import utils",
                &[("utils", "app", Some("utils"))],
            ),
            ("from app.models import *", &[]),
        ];
        for (import, bindings) in cases {
            let expected: Vec<PythonBinding> = bindings
                .iter()
                .map(|(name, module, item)| PythonBinding {
                    name: name.to_string(),
                    module: module.to_string(),
                    item: item.map(String::from),
                })
                .collect();
            assert_eq!(python_bindings(import), expected, "{import}");
        }
        assert_eq!(
            python_wildcard_module("from app.models import *").as_deref(),
            Some("app.models")
        );
        assert_eq!(python_wildcard_module("from app.models import User"), None);
    }

    /// `paths` as a set of project files. Each set has new hasher keys, so
    /// two sets of the same paths usually iterate in different orders.
    fn file_set(paths: &[&str]) -> HashSet<String> {
        paths.iter().map(|path| path.to_string()).collect()
    }

    #[test]
    fn test_resolve_import_to_file_picks_the_closest_of_several_matches() {
        let paths = [
            "app/core/utils.py",
            "lib/utils.py",
            "tests/utils/__init__.py",
            "tools/utils.py",
        ];
        // Many sets, so that a pick that depends on iteration order shows.
        for _ in 0..32 {
            let files = file_set(&paths);
            let resolve = |from: &str| resolve_import_to_file("utils", from, &files);
            // The match with the most directories in common with the
            // importing file.
            assert_eq!(
                resolve("app/api/routes.py").as_deref(),
                Some("app/core/utils.py")
            );
            assert_eq!(
                resolve("tests/api/test_routes.py").as_deref(),
                Some("tests/utils/__init__.py")
            );
            // None in common: the match in the fewest directories, then the
            // first in path order.
            assert_eq!(
                resolve("scripts/deploy.py").as_deref(),
                Some("lib/utils.py")
            );
        }
    }

    #[test]
    fn test_resolve_import_to_file_matches_whole_path_components() {
        let files = file_set(&["app/types.py", "tests/test_sub_types.py"]);
        let resolve = |module: &str, from: &str| resolve_import_to_file(module, from, &files);
        // `types` is not the end of `test_sub_types`, however close it is.
        assert_eq!(
            resolve("types", "tests/test_main.py").as_deref(),
            Some("app/types.py")
        );
        assert_eq!(resolve("sub_types", "tests/test_main.py"), None);
    }

    /// Check that each `(module, importing file, resolved file)` of
    /// `cases` resolves among `files`.
    fn assert_resolves(files: &HashSet<String>, cases: &[(&str, &str, Option<&str>)]) {
        for &(module, from, expected) in cases {
            assert_eq!(
                resolve_import_to_file(module, from, files).as_deref(),
                expected,
                "{module} from {from}"
            );
        }
    }

    #[test]
    fn test_resolve_import_to_file_follows_relative_paths() {
        let files = file_set(&[
            "lib/utils.ts",
            "src/components/index.ts",
            "src/index.ts",
            "src/sub/utils.ts",
            "src/utils.ts",
        ]);
        assert_resolves(
            &files,
            &[
                ("./utils", "src/sub/a.ts", Some("src/sub/utils.ts")),
                ("../utils", "src/sub/a.ts", Some("src/utils.ts")),
                ("../../utils", "src/sub/deep/a.ts", Some("src/utils.ts")),
                ("../../lib/utils", "src/sub/a.ts", Some("lib/utils.ts")),
                ("./sub/../utils", "src/a.ts", Some("src/utils.ts")),
                // A directory: its index file.
                (
                    "../components",
                    "src/sub/a.ts",
                    Some("src/components/index.ts"),
                ),
                ("..", "src/sub/a.ts", Some("src/index.ts")),
            ],
        );
    }

    #[test]
    fn test_resolve_import_to_file_takes_a_relative_path_with_its_extension() {
        let files = file_set(&[
            "scripts/build.js",
            "scripts/build.ts",
            "src/legacy.js",
            "src/router.ts",
            "src/utils.js",
            "src/utils.ts",
        ]);
        assert_resolves(
            &files,
            &[
                // The file the path names, as Node, Deno and Bun load it.
                ("./legacy.js", "src/main.js", Some("src/legacy.js")),
                ("./router.ts", "src/main.ts", Some("src/router.ts")),
                ("../src/legacy.js", "scripts/run.js", Some("src/legacy.js")),
                // The file as written, also when another file has its stem.
                ("./build.ts", "scripts/run.js", Some("scripts/build.ts")),
                ("./utils.js", "src/main.js", Some("src/utils.js")),
                // Without an extension, as before.
                ("./utils", "src/main.ts", Some("src/utils.ts")),
                ("./missing.ts", "src/main.ts", None),
            ],
        );
    }

    #[test]
    fn test_resolve_import_to_file_finds_typescript_sources_of_javascript_paths() {
        let files = file_set(&[
            "src/App.tsx",
            "src/Button.tsx",
            "src/db.ts",
            "src/lib/index.ts",
            "src/sub/trpc.ts",
        ]);
        assert_resolves(
            &files,
            &[
                // An ES module imports a TypeScript file by the name of the
                // JavaScript file it compiles to, as in tRPC's examples.
                ("./db.js", "src/main.ts", Some("src/db.ts")),
                ("./trpc.js", "src/sub/a.ts", Some("src/sub/trpc.ts")),
                ("../db.js", "src/sub/a.ts", Some("src/db.ts")),
                ("./lib/index.js", "src/main.ts", Some("src/lib/index.ts")),
                ("./App.js", "src/main.tsx", Some("src/App.tsx")),
                // `.jsx`: a `.tsx` file whose JSX the compiler keeps.
                ("./Button.jsx", "src/main.tsx", Some("src/Button.tsx")),
                ("./missing.js", "src/main.ts", None),
            ],
        );
    }

    #[test]
    fn test_resolve_import_to_file_counts_python_relative_dots() {
        let files = file_set(&[
            "lib/models.py",
            "pkg/__init__.py",
            "pkg/models.py",
            "pkg/settings/__init__.py",
            "pkg/sub/__init__.py",
            "pkg/sub/deep/views.py",
            "pkg/sub/models.py",
            "pkg/sub/views.py",
        ]);
        assert_resolves(
            &files,
            &[
                // One dot: the package of the importing file.
                (".models", "pkg/sub/views.py", Some("pkg/sub/models.py")),
                // Each further dot: the package above.
                ("..models", "pkg/sub/views.py", Some("pkg/models.py")),
                ("...models", "pkg/sub/deep/views.py", Some("pkg/models.py")),
                (
                    "..settings",
                    "pkg/sub/views.py",
                    Some("pkg/settings/__init__.py"),
                ),
                // Dots after the name: subpackages.
                (".sub.models", "pkg/views.py", Some("pkg/sub/models.py")),
                // `from . import x`, `from .. import x`: the package itself.
                (".", "pkg/sub/views.py", Some("pkg/sub/__init__.py")),
                ("..", "pkg/sub/views.py", Some("pkg/__init__.py")),
            ],
        );

        // The package, not the module next to it with the same name.
        let files = file_set(&["app.py", "app/__init__.py", "app/views.py"]);
        assert_resolves(&files, &[(".", "app/views.py", Some("app/__init__.py"))]);
    }

    #[test]
    fn test_resolve_import_to_file_stops_at_the_project_root() {
        let files = file_set(&["models.py", "utils.ts"]);
        assert_resolves(
            &files,
            &[
                ("../utils", "src/a.ts", Some("utils.ts")),
                ("..models", "pkg/views.py", Some("models.py")),
                // Above the project root.
                ("../utils", "a.ts", None),
                ("../../utils", "src/a.ts", None),
                ("...models", "pkg/views.py", None),
            ],
        );
    }

    #[test]
    fn test_resolve_import_leaves_out_the_python_standard_library() {
        let files = file_set(&[
            "app/main.py",
            "app/types.py",
            "app/utils/logging.py",
            "json/__init__.py",
            "src/types.rs",
        ]);
        let resolve = |module: &str, from: &str| resolve_import(module, from, &files);
        // Python takes these from its standard library, not from a project
        // file of the same name, next to the importing file or elsewhere.
        assert_eq!(resolve("types", "app/main.py"), None);
        assert_eq!(resolve("logging", "app/main.py"), None);
        assert_eq!(resolve("logging.handlers", "app/main.py"), None);
        // A module at the project root comes first.
        assert_eq!(
            resolve("json", "app/main.py").as_deref(),
            Some("json/__init__.py")
        );
        // Relative and qualified imports name the project's modules, and
        // other languages have no such list.
        assert_eq!(
            resolve(".types", "app/main.py").as_deref(),
            Some("app/types.py")
        );
        assert_eq!(
            resolve("app.utils.logging", "app/main.py").as_deref(),
            Some("app/utils/logging.py")
        );
        assert_eq!(
            resolve("types", "src/main.rs").as_deref(),
            Some("src/types.rs")
        );
    }

    #[test]
    fn test_resolve_import_to_file_looks_for_relative_imports_in_one_place() {
        // The modules are not where the imports say, and the files with
        // the same names elsewhere are other modules.
        let files = file_set(&["lib/helpers.ts", "lib/models.py", "lib/sub/models.py"]);
        assert_resolves(
            &files,
            &[
                ("./helpers", "src/a.ts", None),
                (".models", "pkg/views.py", None),
                (".sub.models", "pkg/views.py", None),
            ],
        );
    }

    #[test]
    fn test_rust_owner_is_the_bare_name_of_the_type() {
        assert_eq!(rust_type_name("Sunk<'a>"), Some("Sunk"));
        assert_eq!(rust_type_name("&'a mut Sunk<'a>"), Some("Sunk"));
        assert_eq!(rust_type_name("dyn Flag"), Some("Flag"));
        // Type parameters, and a path that no file names by a bare name.
        assert_eq!(rust_type_name("&'a M"), None);
        assert_eq!(rust_type_name("T2"), None);
        assert_eq!(rust_type_name("std::io::Error"), None);

        let method = "Sunk<'a>::bytes — pub fn bytes(&self) -> &'a [u8] {";
        assert_eq!(
            rust_owner("bytes", "Method", method).as_deref(),
            Some("Sunk")
        );
        let field = rust_owner("Sunk.bytes", "Field", "bytes: &'a [u8]");
        assert_eq!(field.as_deref(), Some("Sunk"));
        assert_eq!(
            rust_owner("new", "Function", "pub fn new() -> Self {"),
            None
        );
    }

    #[test]
    fn test_rust_fields_without_pub_are_seen_below_their_module() {
        let scope = |file, definition| rust_private_scope(file, "Field", definition);
        let lib = scope("crates/matcher/src/lib.rs", "end: usize");
        assert_eq!(lib.as_deref(), Some("crates/matcher/src"));
        let module = scope("crates/searcher/src/searcher/mod.rs", "passthru: bool");
        assert_eq!(module.as_deref(), Some("crates/searcher/src/searcher"));
        let file = scope("crates/searcher/src/testutil.rs", "passthru: bool");
        assert_eq!(file.as_deref(), Some("crates/searcher/src/testutil"));
        assert_eq!(
            scope("tests/util.rs", "dir: PathBuf").as_deref(),
            Some("tests")
        );
        assert_eq!(scope("main.rs", "verbose: bool").as_deref(), Some(""));
        assert_eq!(scope("src/config.rs", "pub(crate) word: bool"), None);
        assert_eq!(scope("src/config.rs", "pub word: bool"), None);
        let method = "Config::word — fn word(&self) -> bool {";
        assert_eq!(rust_private_scope("src/config.rs", "Method", method), None);

        let searcher = "crates/searcher/src/searcher";
        assert!(in_directory(
            "crates/searcher/src/searcher/glue.rs",
            searcher
        ));
        assert!(!in_directory("crates/searcher/src/searcher.rs", searcher));
        assert!(!in_directory(
            "crates/searcher/src/searcher_util.rs",
            searcher
        ));
        assert!(in_directory("build.rs", ""));
    }

    #[test]
    fn test_imported_submodules_are_looked_for_only_in_the_package() {
        let files = file_set(&[
            "app/commands/inspect.py",
            "app/console.py",
            "lib/utils/__init__.py",
            "pkg/__init__.py",
            "pkg/console.py",
            "pkg/sub/__init__.py",
        ]);
        let submodules = |import: &str| imported_submodules(import, "pkg/__init__.py", &files);
        // A module and a subpackage of `pkg`, not the `console.py` elsewhere.
        assert_eq!(
            submodules("from pkg import console, sub"),
            ["pkg/console.py", "pkg/sub/__init__.py"]
        );
        // Names that `pkg/__init__.py` defines. The files with the same
        // names elsewhere are other modules.
        assert!(submodules("from pkg import inspect, utils").is_empty());
        assert_eq!(
            submodules("from . import inspect, console"),
            ["pkg/console.py"]
        );

        // A package at the project root.
        let files = file_set(&["__init__.py", "helpers.py", "lib/helpers.py"]);
        assert_eq!(
            imported_submodules("from . import helpers", "__init__.py", &files),
            ["helpers.py"]
        );
    }

    #[test]
    fn test_namespace_package_submodules_are_looked_for_where_the_import_says() {
        // No `__init__.py`: each directory is a namespace package, as in
        // setuptools' `distutils/compilers`.
        let files = file_set(&[
            "ccompiler.py",
            "compilers/C/base.py",
            "compilers/C/tests/test_unix.py",
            "compilers/C/unix.py",
            "compilers/errors.py",
            "compilers/platform/macos.py",
            "errors.py",
        ]);
        let submodules = |import: &str, file: &str| {
            let module = extract_module_from_import(import);
            namespace_package_submodules(import, &module, file, &files)
        };
        let test_unix = "compilers/C/tests/test_unix.py";
        assert_eq!(
            submodules("from . import base", "compilers/C/unix.py"),
            ["compilers/C/base.py"]
        );
        assert_eq!(
            submodules("from .. import base, unix", test_unix),
            ["compilers/C/base.py", "compilers/C/unix.py"]
        );
        assert_eq!(
            submodules("from ... import errors", test_unix),
            ["compilers/errors.py"]
        );
        assert_eq!(
            submodules("from ..platform import macos", "compilers/C/unix.py"),
            ["compilers/platform/macos.py"]
        );
        assert_eq!(
            submodules("from .compilers.C import base", "ccompiler.py"),
            ["compilers/C/base.py"]
        );
        // No `compilers/C/errors.py`: the files elsewhere are other modules.
        assert!(submodules("from . import errors", "compilers/C/unix.py").is_empty());
        // Only relative Python imports name a namespace package.
        assert!(submodules("from compilers.C import base", "ccompiler.py").is_empty());
        assert!(submodules("import { base } from './compilers/C'", "ccompiler.ts").is_empty());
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

    /// Write each `(path, content)` of `files` under `dir`.
    fn write_files(dir: &Path, files: &[(&str, &str)]) {
        for (path, content) in files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    }

    /// The id of the definition `name` in `file`.
    fn node_in(kg: &KnowledgeGraph, name: &str, file: &str) -> Option<NodeId> {
        kg.all_nodes()
            .find(|n| {
                n.name == name && matches!(&n.source, Source::CodeAnalysis { file: f } if f == file)
            })
            .map(|n| n.id)
    }

    /// Files with a reference to the definition `name` in `file`.
    fn referencing_files(kg: &KnowledgeGraph, name: &str, file: &str) -> Vec<String> {
        let id = node_in(kg, name, file).unwrap_or_else(|| panic!("no {name} in {file}"));
        let mut files: Vec<String> = kg
            .references_to(id)
            .into_iter()
            .map(|r| r.source_file)
            .collect();
        files.sort();
        files.dedup();
        files
    }

    /// A graph without its node ids, to compare two graphs: every node as
    /// `file type name: definition`, and every edge between two of them.
    fn without_ids(kg: &KnowledgeGraph) -> (Vec<String>, Vec<String>) {
        let describe = |id: NodeId| {
            let node = kg.get_node(id).unwrap();
            let file = match &node.source {
                Source::CodeAnalysis { file } => file.as_str(),
                _ => "-",
            };
            format!(
                "{file} {} {}: {}",
                node.node_type, node.name, node.definition
            )
        };
        let mut nodes: Vec<String> = kg.all_nodes().map(|node| describe(node.id)).collect();
        let mut edges: Vec<String> = kg
            .edges
            .iter()
            .map(|e| {
                format!(
                    "{} -{}-> {}",
                    describe(e.from),
                    e.relation_type,
                    describe(e.to)
                )
            })
            .collect();
        nodes.sort();
        edges.sort();
        (nodes, edges)
    }

    /// The graph `chartcode init` builds for the project in `dir` now.
    fn indexed_from_scratch(dir: &Path) -> KnowledgeGraph {
        let mut kg = KnowledgeGraph::new();
        bootstrap_code_at(&mut kg, dir);
        kg
    }

    #[test]
    fn test_bootstrap_resolves_monorepo_package_imports() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "packages/lib/package.json",
                    r#"{"name": "@acme/lib", "main": "dist/index.js"}"#,
                ),
                ("packages/lib/src/index.ts", "export function shared() {}\n"),
                // A second `shared`, so that only the import can pick the right one.
                (
                    "packages/other/src/shared.ts",
                    "export function shared() {}\n",
                ),
                (
                    "packages/app/src/main.ts",
                    "import { shared } from '@acme/lib';\nshared();\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "shared", "packages/lib/src/index.ts"),
            ["packages/app/src/main.ts"]
        );
        assert!(referencing_files(&kg, "shared", "packages/other/src/shared.ts").is_empty());
    }

    #[test]
    fn test_files_are_indexed_in_name_order() {
        let dir = tempdir().unwrap();
        // Created out of name order: depending on the file system, a
        // directory lists its files in creation order, in reverse, or by
        // a hash of their names.
        write_files(
            dir.path(),
            &[
                ("b.py", ""),
                ("lib/z.py", ""),
                ("c.py", ""),
                ("lib/a.py", ""),
                ("a.py", ""),
            ],
        );
        let paths: Vec<String> = collect_parsed_code_files(dir.path())
            .into_iter()
            .map(|file| file.path)
            .collect();
        assert_eq!(paths, ["a.py", "b.py", "c.py", "lib/a.py", "lib/z.py"]);
    }

    #[test]
    fn test_bootstrap_follows_rust_paths_into_workspace_crates() {
        let dir = tempdir().unwrap();
        // `Flag`, `WalkBuilder` and `add` are also defined in another crate,
        // so that only the `use` paths can pick the right ones.
        let (main, skip_bom) = ("crates/core/main.rs", "crates/ignore/tests/skip_bom.rs");
        let (defs, walk, gitignore) = (
            "crates/core/flags/defs.rs",
            "crates/ignore/src/walk.rs",
            "crates/ignore/src/gitignore.rs",
        );
        let other = "crates/other/src/lib.rs";
        let skip_bom_source = "\
use ignore::gitignore::GitignoreBuilder;

fn skip_bom(mut builder: GitignoreBuilder) {
    builder.add();
}
";
        write_files(
            dir.path(),
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"crates/*\"]\n\n[package]\nname = \"rg\"\n\n\
                     [[bin]]\nname = \"rg\"\npath = \"crates/core/main.rs\"\n",
                ),
                (
                    main,
                    "mod flags;\n\nuse crate::flags::defs::Flag;\nuse ignore::WalkBuilder;\n\n\
                     fn run(flag: Flag, walk: WalkBuilder) {}\n",
                ),
                ("crates/core/flags/mod.rs", "pub mod defs;\n"),
                (defs, "pub struct Flag;\n"),
                ("crates/ignore/Cargo.toml", "[package]\nname = \"ignore\"\n"),
                (
                    "crates/ignore/src/lib.rs",
                    "pub mod gitignore;\nmod walk;\n\npub use crate::walk::WalkBuilder;\n",
                ),
                (walk, "pub struct WalkBuilder;\n"),
                (
                    gitignore,
                    "pub struct GitignoreBuilder;\n\nimpl GitignoreBuilder {\n    \
                     pub fn add(&mut self) {}\n    pub fn build(&self) {}\n}\n",
                ),
                (skip_bom, skip_bom_source),
                ("crates/other/Cargo.toml", "[package]\nname = \"other\"\n"),
                (
                    other,
                    "pub struct Flag;\npub struct WalkBuilder;\n\npub fn add() {}\npub fn build() {}\n",
                ),
            ],
        );

        let mut kg = indexed_from_scratch(dir.path());
        let uses = |kg: &KnowledgeGraph, user: &str, name: &str, file: &str| {
            referencing_files(kg, name, file).contains(&user.to_string())
        };
        // `crate::flags::defs::Flag`: from the crate root, main.rs, through
        // flags/mod.rs to flags/defs.rs.
        assert!(uses(&kg, main, "Flag", defs));
        // `ignore::WalkBuilder`: the library root of `ignore`, then its
        // `pub use crate::walk::WalkBuilder`.
        assert!(uses(&kg, main, "WalkBuilder", walk));
        // `ignore::gitignore::GitignoreBuilder`: the module that defines it.
        assert!(uses(&kg, skip_bom, "GitignoreBuilder", gitignore));
        assert!(uses(&kg, skip_bom, "add", gitignore));
        for name in ["Flag", "WalkBuilder", "add"] {
            assert!(!uses(&kg, main, name, other) && !uses(&kg, skip_bom, name, other));
        }

        // The test calls `build` too: indexing the file again resolves the
        // new reference the same way.
        let edited =
            skip_bom_source.replace("builder.add();", "builder.add();\n    builder.build();");
        write_files(dir.path(), &[(skip_bom, &edited)]);
        reindex_file(&mut kg, dir.path(), skip_bom, &edited);
        assert!(uses(&kg, skip_bom, "build", gitignore));
        assert!(!uses(&kg, skip_bom, "build", other));
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );
    }

    #[test]
    fn test_bootstrap_links_to_the_closest_of_two_same_named_modules() {
        let dir = tempdir().unwrap();
        // Both `util.rs` define `DecimalFormatter`. `use crate::util` in
        // hyperlink/mod.rs names the one in its own crate, as in ripgrep.
        let util = "pub struct DecimalFormatter;\n";
        let (printer_util, matcher_util) =
            ("crates/printer/src/util.rs", "crates/matcher/tests/util.rs");
        let hyperlink = "crates/printer/src/hyperlink/mod.rs";
        write_files(
            dir.path(),
            &[
                (printer_util, util),
                (matcher_util, util),
                (
                    hyperlink,
                    "use crate::util::DecimalFormatter;\n\nfn format(f: DecimalFormatter) {}\n",
                ),
            ],
        );

        // Several times: each run iterates over the project files in a
        // different order.
        for _ in 0..8 {
            let kg = indexed_from_scratch(dir.path());
            let used_by_hyperlink = |util: &str| {
                referencing_files(&kg, "DecimalFormatter", util).contains(&hyperlink.to_string())
            };
            assert!(used_by_hyperlink(printer_util));
            assert!(!used_by_hyperlink(matcher_util));
        }
    }

    #[test]
    fn test_bootstrap_only_rust_imports_that_define_a_name_twice_link_neither() {
        let dir = tempdir().unwrap();
        // `Graph::new()` and `Node::new()` are both recorded as a call to
        // `new`: only the type before `::` would tell the two apart.
        let (graph, node) = ("src/graph.rs", "src/node.rs");
        let (both, one) = ("src/both.rs", "src/one.rs");
        // A TypeScript reference links to the first in path order.
        let (ts_a, ts_b, ts_main) = ("web/a.ts", "web/b.ts", "web/main.ts");
        let rust_type = |name: &str| {
            format!(
                "pub struct {name};\n\nimpl {name} {{\n    pub fn new() -> {name} {{\n        {name}\n    }}\n}}\n"
            )
        };
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "mod both;\nmod graph;\nmod node;\nmod one;\n"),
                (graph, &rust_type("Graph")),
                (node, &rust_type("Node")),
                (
                    both,
                    "use crate::{graph::Graph, node::Node};\n\n\
                     fn make() -> (Graph, Node) {\n    (Graph::new(), Node::new())\n}\n",
                ),
                (
                    one,
                    "use crate::graph::Graph;\n\nfn make() -> Graph {\n    Graph::new()\n}\n",
                ),
                (ts_a, "export function helper() {}\n"),
                (
                    ts_b,
                    "export function helper() {}\nexport function other() {}\n",
                ),
                (
                    ts_main,
                    "import { helper } from './a';\nimport { other } from './b';\n\nhelper();\nother();\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(referencing_files(&kg, "new", graph), [one]);
        assert!(referencing_files(&kg, "new", node).is_empty());
        assert_eq!(referencing_files(&kg, "helper", ts_a), [ts_main]);
        assert!(referencing_files(&kg, "helper", ts_b).is_empty());
    }

    #[test]
    fn test_bootstrap_rust_names_imported_from_outside_the_project_name_nothing_in_it() {
        let dir = tempdir().unwrap();
        // `Debug` in flags.rs is the trait of `std::fmt`, not the struct of
        // defs.rs, although the project defines no other `Debug`.
        let (defs, flags, doc) = ("src/defs.rs", "src/flags.rs", "src/doc.rs");
        write_files(
            dir.path(),
            &[
                ("src/lib.rs", "mod defs;\nmod doc;\nmod flags;\n"),
                (defs, "pub struct Debug;\n"),
                (flags, "use std::fmt::Debug;\n\npub trait Flag: Debug {}\n"),
                (
                    doc,
                    "use crate::defs::Debug;\n\nfn document(flag: Debug) {}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        // defs.rs names its own `Debug` too.
        let users = referencing_files(&kg, "Debug", defs);
        assert!(users.contains(&doc.to_string()));
        assert!(!users.contains(&flags.to_string()));
    }

    #[test]
    fn test_bootstrap_rust_method_calls_name_methods_of_the_types_a_file_names() {
        let dir = tempdir().unwrap();
        // The project defines `is_empty` once, but a call on a `Vec` does
        // not mean it: only a file that names `GlobSet` may.
        let set = "src/set.rs";
        let (named, unnamed, module) = ("src/named.rs", "src/unnamed.rs", "src/module.rs");
        let vec_is_empty = "fn check(v: Vec<u8>) -> bool {\n    v.is_empty()\n}\n";
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "mod module;\nmod named;\nmod set;\nmod unnamed;\n",
                ),
                (
                    set,
                    "pub struct GlobSet;\n\nimpl GlobSet {\n    pub fn is_empty(&self) -> bool {\n        true\n    }\n}\n",
                ),
                (
                    named,
                    "use crate::set::GlobSet;\n\nfn check(set: &GlobSet) -> bool {\n    set.is_empty()\n}\n",
                ),
                (unnamed, vec_is_empty),
                // Importing the module does not name the type.
                (module, &format!("use crate::set;\n\n{vec_is_empty}")),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(referencing_files(&kg, "is_empty", set), [named]);
    }

    #[test]
    fn test_bootstrap_rust_method_calls_reach_provided_methods_not_free_functions() {
        let dir = tempdir().unwrap();
        let (util, flag) = ("src/util.rs", "src/flag.rs");
        let (method, path, complete) = ("src/method.rs", "src/path.rs", "src/complete.rs");
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "mod complete;\nmod flag;\nmod method;\nmod path;\nmod util;\n",
                ),
                (util, "pub fn truncate(s: &str) -> &str {\n    s\n}\n"),
                (
                    flag,
                    "pub trait Flag {\n    fn doc_choices(&self) -> Vec<String> {\n        Vec::new()\n    }\n}\n\n\
                     pub fn flags() -> Vec<Box<dyn Flag>> {\n    Vec::new()\n}\n",
                ),
                // `Vec::truncate`, not the function of util.rs.
                (
                    method,
                    "use crate::util;\n\nfn shorten(mut v: Vec<u8>) {\n    v.truncate(1);\n}\n",
                ),
                (
                    path,
                    "use crate::util;\n\nfn shorten(s: &str) -> &str {\n    util::truncate(s)\n}\n",
                ),
                // A call on a `dyn Flag` that the file never names.
                (
                    complete,
                    "use crate::flag;\n\nfn complete() {\n    for flag in flag::flags() {\n        flag.doc_choices();\n    }\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(referencing_files(&kg, "truncate", util), [path]);
        assert_eq!(referencing_files(&kg, "doc_choices", flag), [complete]);
    }

    #[test]
    fn test_bootstrap_rust_field_accesses_prefer_the_types_a_file_names() {
        let dir = tempdir().unwrap();
        let (report, stats) = ("src/report.rs", "src/stats.rs");
        let (named, unnamed) = ("src/named.rs", "src/unnamed.rs");
        write_files(
            dir.path(),
            &[
                (
                    "src/lib.rs",
                    "mod named;\nmod report;\nmod stats;\nmod unnamed;\n",
                ),
                (
                    report,
                    "pub struct Report {\n    pub added: usize,\n}\n\npub fn report() -> Report {\n    todo!()\n}\n",
                ),
                (stats, "pub struct Stats {\n    pub added: usize,\n}\n"),
                // Both imported modules define a field `added`.
                (
                    named,
                    "use crate::{report, stats::Stats};\n\nfn added(stats: &Stats) -> usize {\n    stats.added\n}\n",
                ),
                // A file can read a field of a type it does not name.
                (
                    unnamed,
                    "use crate::report;\n\nfn added() -> usize {\n    report::report().added\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(referencing_files(&kg, "Stats.added", stats), [named]);
        assert_eq!(referencing_files(&kg, "Report.added", report), [unnamed]);
    }

    #[test]
    fn test_bootstrap_rust_fields_without_pub_are_seen_only_below_their_module() {
        let dir = tempdir().unwrap();
        // `Match.end` has no `pub`: Rust lets only the matcher crate read
        // it. The printer reads the `end` of a `Range`.
        let matcher = "crates/matcher/src/lib.rs";
        let (lines, printer) = ("crates/matcher/src/lines.rs", "crates/printer/src/lib.rs");
        write_files(
            dir.path(),
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
                (
                    "crates/matcher/Cargo.toml",
                    "[package]\nname = \"grep-matcher\"\n",
                ),
                (
                    matcher,
                    "mod lines;\n\npub struct Match {\n    end: usize,\n}\n",
                ),
                (
                    lines,
                    "use crate::Match;\n\nfn end(m: &Match) -> usize {\n    m.end\n}\n",
                ),
                (
                    "crates/printer/Cargo.toml",
                    "[package]\nname = \"grep-printer\"\n",
                ),
                (
                    printer,
                    "use grep_matcher::Match;\n\nfn end(m: &Match, range: std::ops::Range<usize>) -> usize {\n    range.end\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(referencing_files(&kg, "Match.end", matcher), [lines]);
    }

    #[test]
    fn test_bootstrap_rust_globs_name_the_types_of_a_module_or_one_enum() {
        let dir = tempdir().unwrap();
        // `use ignore::WalkState::*` imports the variants of `WalkState`,
        // not the other types of lib.rs: `drop(tx)` is not `TempDir::drop`.
        // `use crate::*` imports them all.
        let lib = "crates/ignore/src/lib.rs";
        let (walk, util) = (
            "crates/ignore/examples/walk.rs",
            "crates/ignore/src/util.rs",
        );
        write_files(
            dir.path(),
            &[
                ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
                ("crates/ignore/Cargo.toml", "[package]\nname = \"ignore\"\n"),
                (
                    lib,
                    "mod util;\n\npub enum WalkState {\n    Continue,\n    Quit,\n}\n\n\
                     pub struct TempDir;\n\nimpl TempDir {\n    pub fn path(&self) -> &str {\n        \"\"\n    }\n}\n\n\
                     impl Drop for TempDir {\n    fn drop(&mut self) {}\n}\n\n\
                     pub fn temp_dir() -> TempDir {\n    TempDir\n}\n",
                ),
                (
                    walk,
                    "use ignore::WalkState::*;\n\nfn main() {\n    let tx = vec![Continue, Quit];\n    drop(tx);\n}\n",
                ),
                (
                    util,
                    "use crate::*;\n\nfn show() -> usize {\n    temp_dir().path().len()\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert!(referencing_files(&kg, "drop", lib).is_empty());
        assert_eq!(referencing_files(&kg, "path", lib), [util]);
    }

    #[test]
    fn test_bootstrap_builds_the_same_graph_every_time() {
        let dir = tempdir().unwrap();
        // Imports that several files could satisfy, as in ripgrep and
        // fastapi, next to files whose names only end with the module's.
        let temp_dir = "pub struct TempDir;\n";
        let slugify = "def slugify(text):\n    return text\n";
        let (walk, routes) = ("crates/ignore/src/walk.rs", "app/api/routes.py");
        write_files(
            dir.path(),
            &[
                (
                    walk,
                    "use crate::tests::TempDir;\n\nfn walk(dir: TempDir) {}\n",
                ),
                ("crates/ignore/tests/gitignore_matched_tests.rs", temp_dir),
                ("crates/matcher/tests/tests.rs", temp_dir),
                ("tests/tests.rs", temp_dir),
                (routes, "from utils import slugify\n\nslugify('a b')\n"),
                ("app/core/utils.py", slugify),
                ("app/string_utils.py", slugify),
                ("lib/utils.py", slugify),
            ],
        );

        // Each run iterates over new hash sets, so in a different order.
        let graph = without_ids(&indexed_from_scratch(dir.path()));
        for _ in 0..8 {
            assert_eq!(without_ids(&indexed_from_scratch(dir.path())), graph);
        }

        // `tests` and `utils` name whole files: the closest `tests.rs` and
        // `utils.py`, never `gitignore_matched_tests.rs` or `string_utils.py`.
        let kg = indexed_from_scratch(dir.path());
        let uses = |user: &str, name: &str, file: &str| {
            referencing_files(&kg, name, file).contains(&user.to_string())
        };
        assert!(uses(walk, "TempDir", "crates/matcher/tests/tests.rs"));
        assert!(!uses(walk, "TempDir", "tests/tests.rs"));
        assert!(!uses(
            walk,
            "TempDir",
            "crates/ignore/tests/gitignore_matched_tests.rs"
        ));
        assert!(uses(routes, "slugify", "app/core/utils.py"));
        assert!(!uses(routes, "slugify", "lib/utils.py"));
        assert!(!uses(routes, "slugify", "app/string_utils.py"));
    }

    #[test]
    fn test_bootstrap_resolves_aliased_and_comma_separated_python_imports() {
        let dir = tempdir().unwrap();
        // Several definitions of each name, so that only the imports can
        // pick the right one.
        let slugify = "def slugify(text):\n    return text\n";
        let user = "class User:\n    pass\n";
        let (aliased, listed) = ("scripts/aliased.py", "scripts/listed.py");
        write_files(
            dir.path(),
            &[
                ("app/utils.py", slugify),
                ("lib/text.py", slugify),
                // Python takes `logging` from its standard library, also
                // when it is not the first module of an import.
                ("app/logging.py", slugify),
                ("app/models.py", user),
                ("lib/models.py", user),
                (aliased, "import app.utils as u\n\nu.slugify('a b')\n"),
                (
                    listed,
                    "import app.models, logging, app.utils as u\n\n\
                     u.slugify('a b')\napp.models.User()\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "slugify", "app/utils.py"),
            [aliased, listed]
        );
        assert!(referencing_files(&kg, "slugify", "lib/text.py").is_empty());
        assert!(referencing_files(&kg, "slugify", "app/logging.py").is_empty());
        assert_eq!(referencing_files(&kg, "User", "app/models.py"), [listed]);
        assert!(referencing_files(&kg, "User", "lib/models.py").is_empty());
    }

    #[test]
    fn test_bootstrap_resolves_a_python_name_through_the_module_its_qualifier_names() {
        let dir = tempdir().unwrap();
        // Both modules are imported by both files, so only the qualifier
        // can pick the right `slugify`.
        let slugify = "def slugify(text):\n    return text\n";
        let imports = "import lib.text as t, app.utils as u\n\n";
        let (text_user, utils_user) = ("scripts/text_user.py", "scripts/utils_user.py");
        write_files(
            dir.path(),
            &[
                ("app/utils.py", slugify),
                ("lib/text.py", slugify),
                (text_user, &format!("{imports}t.slugify('a b')\n")),
                (utils_user, &format!("{imports}u.slugify('a b')\n")),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "slugify", "lib/text.py"),
            [text_user]
        );
        assert_eq!(
            referencing_files(&kg, "slugify", "app/utils.py"),
            [utils_user]
        );
    }

    #[test]
    fn test_bootstrap_follows_each_way_python_binds_a_name_to_a_module() {
        let dir = tempdir().unwrap();
        let slugify = "def slugify(text):\n    return text\n";
        let (dotted, from_import, package) = (
            "scripts/dotted.py",
            "scripts/from_import.py",
            "scripts/package.py",
        );
        let files = [
            ("app/__init__.py", ""),
            ("app/utils.py", slugify),
            // `lib.slugify` is the function that lib/__init__.py imports.
            ("lib/__init__.py", "from lib.text import slugify\n"),
            ("lib/text.py", slugify),
            (
                dotted,
                "import app.utils\nimport lib.text\n\napp.utils.slugify('a b')\n",
            ),
            (
                from_import,
                "from app import utils as helpers\nfrom lib import text\n\n\
                 text.slugify('a b')\n",
            ),
            (package, "import app.utils, lib\n\nlib.slugify('a b')\n"),
        ];
        write_files(dir.path(), &files);

        let mut kg = indexed_from_scratch(dir.path());

        assert_eq!(referencing_files(&kg, "slugify", "app/utils.py"), [dotted]);
        assert_eq!(
            referencing_files(&kg, "slugify", "lib/text.py"),
            [from_import, package]
        );
        // Indexing each file again gives the graph that init builds.
        for (file, source) in files {
            reindex_file(&mut kg, dir.path(), file, source);
        }
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );
    }

    #[test]
    fn test_bootstrap_links_a_python_name_only_to_what_its_module_has() {
        let dir = tempdir().unwrap();
        let user = "scripts/use.py";
        let files = [
            (
                "app/__init__.py",
                "from app.models import User\nfrom app.shapes import *\n\
                 from packaging.version import parse as parse_version\n",
            ),
            ("app/models.py", "class User:\n    pass\n"),
            ("app/shapes.py", "def circle():\n    pass\n"),
            // One definition of each name in the project, which a name on
            // its own would link to.
            (
                "lib/text.py",
                "def slugify(text):\n    return text\n\n\
                 def parse_version(text):\n    return text\n",
            ),
            ("lib/arrays.py", "def zeros(n):\n    return [0] * n\n"),
            (
                user,
                "import app\nimport numpy as np\n\n\
                 app.User()\napp.circle()\napp.slugify('a b')\n\
                 app.parse_version('1.0')\nnp.zeros(3)\n",
            ),
        ];
        write_files(dir.path(), &files);

        let mut kg = indexed_from_scratch(dir.path());

        // What app/__init__.py imports from a project module, which it
        // references itself.
        let importer_and_user = ["app/__init__.py", user];
        assert_eq!(
            referencing_files(&kg, "User", "app/models.py"),
            importer_and_user
        );
        assert_eq!(
            referencing_files(&kg, "circle", "app/shapes.py"),
            importer_and_user
        );
        // Not in the module, imported from outside the project, or from a
        // module outside the project: no link to a namesake.
        assert!(referencing_files(&kg, "slugify", "lib/text.py").is_empty());
        assert!(referencing_files(&kg, "parse_version", "lib/text.py").is_empty());
        assert!(referencing_files(&kg, "zeros", "lib/arrays.py").is_empty());
        // Indexing each file again gives the graph that init builds.
        for (file, source) in files {
            reindex_file(&mut kg, dir.path(), file, source);
        }
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );
    }

    /// Index `files` in a new directory with `init`, check the graph with
    /// `check`, then index each file again with `reindex` and check that
    /// this gives the graph that `init` builds.
    fn assert_init_and_reindex(files: &[(&str, &str)], check: impl Fn(&KnowledgeGraph)) {
        let dir = tempdir().unwrap();
        write_files(dir.path(), files);
        let mut kg = indexed_from_scratch(dir.path());
        check(&kg);
        for (file, source) in files {
            reindex_file(&mut kg, dir.path(), file, source);
        }
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );
    }

    #[test]
    fn test_bootstrap_follows_python_re_exports_through_several_modules() {
        let user = "scripts/train.py";
        let files = [
            // As in httpx and torch: each name is re-exported twice
            // before the module that defines it.
            (
                "web/__init__.py",
                "from ._transports import *\nfrom web.autograd import no_grad as no_grad\n",
            ),
            (
                "web/_transports/__init__.py",
                "from .base import *\nfrom .mock import *\n",
            ),
            (
                "web/_transports/base.py",
                "class BaseTransport:\n    pass\n",
            ),
            (
                "web/_transports/mock.py",
                "from .base import BaseTransport\n\n\
                 class MockTransport(BaseTransport):\n    pass\n",
            ),
            (
                "web/autograd/__init__.py",
                "from .grad_mode import no_grad\n",
            ),
            ("web/autograd/grad_mode.py", "class no_grad:\n    pass\n"),
            ("web/nn/__init__.py", "from web.nn.modules import *\n"),
            (
                "web/nn/modules/__init__.py",
                "from .module import Module\nfrom .activation import ReLU\n",
            ),
            ("web/nn/modules/module.py", "class Module:\n    pass\n"),
            (
                "web/nn/modules/activation.py",
                "from .module import Module\n\nclass ReLU(Module):\n    pass\n",
            ),
            // A second definition of each name, which only the chain of
            // re-exports tells apart.
            (
                "lib/copies.py",
                "class MockTransport:\n    pass\n\nclass no_grad:\n    pass\n\n\
                 class Module:\n    pass\n\nclass ReLU:\n    pass\n",
            ),
            (
                user,
                "import web\nfrom web import nn\n\n\
                 web.MockTransport()\n\nwith web.no_grad():\n    pass\n\n\
                 class Net(web.nn.Module):\n    pass\n\nnn.ReLU()\n",
            ),
        ];
        assert_init_and_reindex(&files, |kg| {
            let used_by_user = |name: &str, file: &str| {
                referencing_files(kg, name, file).contains(&user.to_string())
            };
            assert!(used_by_user("MockTransport", "web/_transports/mock.py"));
            assert!(used_by_user("no_grad", "web/autograd/grad_mode.py"));
            assert!(used_by_user("Module", "web/nn/modules/module.py"));
            assert!(used_by_user("ReLU", "web/nn/modules/activation.py"));
            for name in ["MockTransport", "no_grad", "Module", "ReLU"] {
                assert!(referencing_files(kg, name, "lib/copies.py").is_empty());
            }
        });
    }

    #[test]
    fn test_bootstrap_keeps_the_rules_of_each_python_re_export_along_a_chain() {
        let user = "scripts/use.py";
        let files = [
            (
                "pkg/__init__.py",
                "from .core import *\nfrom .core import _hidden as hidden\n\
                 from pkg._C import *\n",
            ),
            (
                "pkg/core/__init__.py",
                "from .impl import *\nfrom .impl import _build as build_fast\n",
            ),
            (
                "pkg/core/impl.py",
                "def render():\n    pass\n\ndef _build():\n    pass\n\n\
                 def _hidden():\n    pass\n\ndef _render_page():\n    pass\n",
            ),
            // Two modules that import `*` from each other.
            ("pkg/a.py", "from .b import *\n"),
            ("pkg/b.py", "from .a import *\n\ndef thing():\n    pass\n"),
            // torch's dtypes come from its compiled `torch._C`; a class of
            // the same name elsewhere is another thing.
            ("pkg/_numpy/_dtypes.py", "class float32:\n    pass\n"),
            (
                user,
                "import pkg\nfrom pkg import a\n\n\
                 pkg.render()\npkg.build_fast()\npkg._render_page()\npkg.hidden()\n\
                 a.thing()\na.missing()\npkg.float32\n",
            ),
        ];
        assert_init_and_reindex(&files, |kg| {
            let impl_users = |name: &str| referencing_files(kg, name, "pkg/core/impl.py");
            // `*` imports public names, at every level.
            assert!(impl_users("render").contains(&user.to_string()));
            // `from x import a as name` maps `name` to `a`, also further
            // down a chain: `build_fast` is public where `*` imports it.
            assert!(impl_users("_build").contains(&user.to_string()));
            // `_render_page` is private, so `*` does not import it, and
            // neither does it import `_hidden` into pkg/core.
            assert!(!impl_users("_render_page").contains(&user.to_string()));
            assert!(!impl_users("_hidden").contains(&user.to_string()));
            // Through a cycle of `*` imports.
            assert!(referencing_files(kg, "thing", "pkg/b.py").contains(&user.to_string()));
            assert!(referencing_files(kg, "float32", "pkg/_numpy/_dtypes.py").is_empty());
        });
    }

    #[test]
    fn test_bootstrap_follows_python_re_exports_a_bounded_number_of_times() {
        // m0 imports `*` from m1, and so on to the last module, which
        // defines `leaf`: m1 is MAX_RE_EXPORT_DEPTH re-exports away from
        // it, m0 one more.
        let last = MAX_RE_EXPORT_DEPTH + 1;
        let mut sources: Vec<(String, String)> = (0..last)
            .map(|k| {
                (
                    format!("deep/m{k}.py"),
                    format!("from .m{} import *\n", k + 1),
                )
            })
            .collect();
        sources.push((format!("deep/m{last}.py"), "def leaf():\n    pass\n".into()));
        sources.push(("deep/__init__.py".into(), String::new()));
        let (near, far) = ("scripts/near.py", "scripts/far.py");
        sources.push((near.into(), "from deep import m1\n\nm1.leaf()\n".into()));
        sources.push((far.into(), "from deep import m0\n\nm0.leaf()\n".into()));
        let files: Vec<(&str, &str)> = sources
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str()))
            .collect();
        assert_init_and_reindex(&files, |kg| {
            let users = referencing_files(kg, "leaf", &format!("deep/m{last}.py"));
            assert!(users.contains(&near.to_string()));
            assert!(!users.contains(&far.to_string()));
        });
    }

    #[test]
    fn test_bootstrap_resolves_a_python_name_through_the_submodules_its_qualifier_names() {
        let dir = tempdir().unwrap();
        let slugify = "def slugify(text):\n    return text\n";
        let (walk, root) = ("scripts/walk.py", "scripts/root.py");
        write_files(
            dir.path(),
            &[
                ("app/__init__.py", "def version():\n    return '1'\n"),
                ("app/text/__init__.py", ""),
                ("app/text/slug.py", slugify),
                ("lib/__init__.py", "def version():\n    return '2'\n"),
                ("lib/slug.py", slugify),
                (
                    walk,
                    "import app as a\nimport lib.slug\n\na.text.slug.slugify('a b')\n",
                ),
                // `import app.text.slug` binds `app` too.
                (
                    root,
                    "import app.text.slug\nimport lib.slug\n\napp.version()\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "slugify", "app/text/slug.py"),
            [walk]
        );
        assert!(referencing_files(&kg, "slugify", "lib/slug.py").is_empty());
        assert_eq!(referencing_files(&kg, "version", "app/__init__.py"), [root]);
        assert!(referencing_files(&kg, "version", "lib/__init__.py").is_empty());
    }

    #[test]
    fn test_bootstrap_does_not_link_python_standard_library_imports_to_project_modules() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "app/utils/logging.py",
                    "class Formatter:\n    def format(self, record):\n        return ''\n",
                ),
                // A second `format`, so that only an import can pick one.
                (
                    "app/templates.py",
                    "class Template:\n    def format(self, **values):\n        return ''\n",
                ),
                (
                    "app/report.py",
                    "import logging\n\n\ndef title(name):\n    return '{}'.format(name)\n",
                ),
                (
                    "app/main.py",
                    "from app.utils.logging import Formatter\n\nFormatter().format(None)\n",
                ),
            ],
        );

        // `import logging` loads the standard library's `logging`, so the
        // `format` of report.py is not the project's.
        let kg = indexed_from_scratch(dir.path());
        assert_eq!(
            referencing_files(&kg, "format", "app/utils/logging.py"),
            ["app/main.py"]
        );
    }

    #[test]
    fn test_bootstrap_looks_for_imported_submodules_only_in_the_package() {
        let dir = tempdir().unwrap();
        // As in pip: `inspect` is a function that rich's `__init__.py`
        // defines, and `commands/inspect.py` is another module. Two
        // definitions of each name, so that only the imports can pick one.
        let console = "class Console:\n    pass\n";
        let command = |class: &str| format!("class {class}:\n    def run(self):\n        pass\n");
        write_files(
            dir.path(),
            &[
                ("rich/__init__.py", "def inspect(obj):\n    return obj\n"),
                ("rich/console.py", console),
                ("lib/console.py", console),
                (
                    "rich/diagnose.py",
                    "from rich import console, inspect\n\n\n\
                     def report(command):\n    inspect(console.Console())\n    command.run()\n",
                ),
                ("commands/inspect.py", &command("InspectCommand")),
                ("commands/install.py", &command("InstallCommand")),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "Console", "rich/console.py"),
            ["rich/diagnose.py"]
        );
        assert!(referencing_files(&kg, "Console", "lib/console.py").is_empty());
        // diagnose.py imports no `run`.
        assert!(referencing_files(&kg, "run", "commands/inspect.py").is_empty());
    }

    #[test]
    fn test_bootstrap_finds_submodules_of_namespace_packages() {
        let dir = tempdir().unwrap();
        // As in setuptools' `distutils/compilers`, whose directories have
        // no `__init__.py`. Two `Compiler` classes, so that only the import
        // can pick one.
        let compiler = "class Compiler:\n    pass\n";
        write_files(
            dir.path(),
            &[
                ("compilers/C/base.py", compiler),
                ("legacy/base.py", compiler),
                (
                    "compilers/C/unix.py",
                    "from . import base\n\n\nclass UnixCompiler(base.Compiler):\n    pass\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "Compiler", "compilers/C/base.py"),
            ["compilers/C/unix.py"]
        );
        assert!(referencing_files(&kg, "Compiler", "legacy/base.py").is_empty());
    }

    #[test]
    fn test_bootstrap_resolves_parent_relative_imports() {
        let dir = tempdir().unwrap();
        // Two definitions of each name, so that only the import can pick
        // the right one.
        let helper = "export function helper() {}\n";
        let user = "class User:\n    pass\n";
        write_files(
            dir.path(),
            &[
                (
                    "src/sub/a.ts",
                    "import { helper } from '../utils';\n\nhelper();\n",
                ),
                (
                    "src/b.ts",
                    "import { helper } from './utils';\n\nhelper();\n",
                ),
                ("src/utils.ts", helper),
                ("lib/utils.ts", helper),
                (
                    "pkg/sub/views.py",
                    "from ..models import User\n\n\ndef make() -> User:\n    return User()\n",
                ),
                ("pkg/__init__.py", ""),
                ("pkg/sub/__init__.py", ""),
                ("pkg/models.py", user),
                ("lib/__init__.py", ""),
                ("lib/models.py", user),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "helper", "src/utils.ts"),
            ["src/b.ts", "src/sub/a.ts"]
        );
        assert!(referencing_files(&kg, "helper", "lib/utils.ts").is_empty());
        assert_eq!(
            referencing_files(&kg, "User", "pkg/models.py"),
            ["pkg/sub/views.py"]
        );
        assert!(referencing_files(&kg, "User", "lib/models.py").is_empty());
    }

    #[test]
    fn test_bootstrap_resolves_imports_that_name_the_javascript_file() {
        let dir = tempdir().unwrap();
        // The server imports db.ts, trpc.ts and render.tsx by the names of
        // the JavaScript files they compile to, as tRPC's examples do. Each
        // name is defined twice, so that only the import can pick the
        // right one.
        let get_user = "export function getUser() {}\n";
        let router = "export function router() {}\n";
        let render = "export function render() {}\n";
        let helper = "export function helper() {}\n";
        write_files(
            dir.path(),
            &[
                (
                    "src/server/index.ts",
                    "import { getUser } from './db.js';\n\
                     import { router } from '../trpc.js';\n\
                     import { render } from '../ui/render.jsx';\n\
                     \n\
                     getUser();\nrouter();\nrender();\n",
                ),
                ("src/server/db.ts", get_user),
                ("src/trpc.ts", router),
                ("src/ui/render.tsx", render),
                ("lib/db.ts", get_user),
                ("lib/trpc.ts", router),
                ("lib/render.tsx", render),
                // A JavaScript file imported by its own name.
                (
                    "scripts/main.js",
                    "import { helper } from './helper.js';\n\nhelper();\n",
                ),
                ("scripts/helper.js", helper),
                ("lib/helper.js", helper),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        for (name, file, user) in [
            ("getUser", "src/server/db.ts", "src/server/index.ts"),
            ("router", "src/trpc.ts", "src/server/index.ts"),
            ("render", "src/ui/render.tsx", "src/server/index.ts"),
            ("helper", "scripts/helper.js", "scripts/main.js"),
        ] {
            assert_eq!(referencing_files(&kg, name, file), [user], "{file}");
        }
        for (name, file) in [
            ("getUser", "lib/db.ts"),
            ("router", "lib/trpc.ts"),
            ("render", "lib/render.tsx"),
            ("helper", "lib/helper.js"),
        ] {
            assert!(referencing_files(&kg, name, file).is_empty(), "{file}");
        }
    }

    const MODELS_PY: &str = "\
class User:
    def __init__(self, email: str, password_hash: str):
        self.email = email
        self.password_hash = password_hash


def make_user(email: str) -> User:
    return User(email=email, password_hash=\"\")
";

    const AUTH_PY: &str = "\
from app.models import User, make_user


def register(email: str) -> User:
    return make_user(email)


def check_password(user: User, password: str) -> bool:
    return user.password_hash == password
";

    #[test]
    fn test_reindex_python_edit() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[("app/models.py", MODELS_PY), ("app/auth.py", AUTH_PY)],
        );
        let mut kg = indexed_from_scratch(dir.path());
        let user = node_in(&kg, "User", "app/models.py").unwrap();
        assert_eq!(
            referencing_files(&kg, "make_user", "app/models.py"),
            ["app/auth.py"]
        );

        // Rename `make_user` and give `User` a new field.
        let models = MODELS_PY
            .replace("make_user", "create_user")
            .replace("password_hash: str)", "password_hash: str, admin: bool)")
            .replace(
                "self.password_hash = password_hash\n",
                "self.password_hash = password_hash\n        self.admin = admin\n",
            );
        write_files(dir.path(), &[("app/models.py", &models)]);
        reindex_file(&mut kg, dir.path(), "app/models.py", &models);

        assert!(node_in(&kg, "make_user", "app/models.py").is_none());
        assert!(node_in(&kg, "create_user", "app/models.py").is_some());
        assert!(node_in(&kg, "User.admin", "app/models.py").is_some());
        // `User` keeps its node, and auth.py's references to it and to
        // its fields stay.
        assert_eq!(node_in(&kg, "User", "app/models.py"), Some(user));
        assert_eq!(kg.nodes_by_type("Struct").len(), 1);
        for name in ["User", "User.password_hash"] {
            assert_eq!(
                referencing_files(&kg, name, "app/models.py"),
                ["app/auth.py", "app/models.py"]
            );
        }
        // The same graph as indexing the edited project from scratch.
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );

        // auth.py follows the rename.
        let auth = AUTH_PY.replace("make_user", "create_user");
        write_files(dir.path(), &[("app/auth.py", &auth)]);
        reindex_file(&mut kg, dir.path(), "app/auth.py", &auth);

        assert_eq!(
            referencing_files(&kg, "create_user", "app/models.py"),
            ["app/auth.py"]
        );
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );
    }

    #[test]
    fn test_bootstrap_links_python_keywords_to_attributes_not_parameters() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "app/compiler.py",
                    "\
class Compiler:
    def __init__(self, verbose: bool = False):
        self.verbose = verbose
        self.output_dir = None

    def link(self, objects: list, target_lang: str = \"c\") -> None:
        pass
",
                ),
                (
                    "app/build_ext.py",
                    "\
from app.compiler import Compiler


def run(objects: list) -> None:
    compiler = Compiler(verbose=True)
    compiler.output_dir = \"out\"
    compiler.link(objects, target_lang=\"c++\")
",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        // `target_lang` is a parameter of `link`, not a field of
        // `Compiler`: the keyword argument writes nothing.
        assert!(node_in(&kg, "Compiler.target_lang", "app/compiler.py").is_none());
        let build_ext = node_in(&kg, "app/build_ext.py", "app/build_ext.py").unwrap();
        let mut written: Vec<&str> = kg
            .edges
            .iter()
            .filter(|edge| edge.from == build_ext && edge.relation_type == "writes")
            .map(|edge| kg.get_node(edge.to).unwrap().name.as_str())
            .collect();
        written.sort();
        assert_eq!(written, ["Compiler.output_dir", "Compiler.verbose"]);
        // The attributes that `__init__` sets are fields, typed or not.
        for field in ["Compiler.verbose", "Compiler.output_dir"] {
            assert_eq!(
                referencing_files(&kg, field, "app/compiler.py"),
                ["app/build_ext.py", "app/compiler.py"]
            );
        }
    }

    const LIB_INDEX_TS: &str = "\
import { Client } from './client';
export { Client };
export function shared(): string { return 'lib'; }
export function version(): string { return '1'; }
";

    const MAIN_TS: &str = "\
import { shared, version, Client } from '@acme/lib';
shared();
version();
";

    #[test]
    fn test_reindex_typescript_edit() {
        let dir = tempdir().unwrap();
        // `shared`, `Client` and `connect` are also defined in another
        // package, so main.ts can only reach the right ones through its
        // imports: `shared` directly, `Client` through index.ts.
        let client = "export class Client {\n  connect(): void {}\n}\n";
        write_files(
            dir.path(),
            &[
                (
                    "packages/lib/package.json",
                    r#"{"name": "@acme/lib", "main": "dist/index.js"}"#,
                ),
                ("packages/lib/src/index.ts", LIB_INDEX_TS),
                ("packages/lib/src/client.ts", client),
                ("packages/other/src/client.ts", client),
                (
                    "packages/other/src/shared.ts",
                    "export function shared(): string { return 'other'; }\n",
                ),
                ("packages/app/src/main.ts", MAIN_TS),
            ],
        );
        let mut kg = indexed_from_scratch(dir.path());
        let version = node_in(&kg, "version", "packages/lib/src/index.ts").unwrap();
        let (lib, other, main) = (
            "packages/lib/src/client.ts",
            "packages/other/src/client.ts",
            "packages/app/src/main.ts",
        );

        // main.ts starts using the client.
        let edited_main = format!("{MAIN_TS}new Client().connect();\n");
        write_files(dir.path(), &[(main, &edited_main)]);
        reindex_file(&mut kg, dir.path(), main, &edited_main);

        for name in ["Client", "connect"] {
            assert!(referencing_files(&kg, name, lib).contains(&main.to_string()));
            assert!(!referencing_files(&kg, name, other).contains(&main.to_string()));
        }
        assert_eq!(
            referencing_files(&kg, "shared", "packages/lib/src/index.ts"),
            [main]
        );
        assert!(referencing_files(&kg, "shared", "packages/other/src/shared.ts").is_empty());
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );

        // The library renames `shared`.
        let index = LIB_INDEX_TS.replace("shared", "sharedValue");
        write_files(dir.path(), &[("packages/lib/src/index.ts", &index)]);
        reindex_file(&mut kg, dir.path(), "packages/lib/src/index.ts", &index);

        assert!(node_in(&kg, "shared", "packages/lib/src/index.ts").is_none());
        assert!(node_in(&kg, "sharedValue", "packages/lib/src/index.ts").is_some());
        // `version` keeps its node and main.ts's reference to it.
        assert_eq!(
            node_in(&kg, "version", "packages/lib/src/index.ts"),
            Some(version)
        );
        assert_eq!(
            referencing_files(&kg, "version", "packages/lib/src/index.ts"),
            [main]
        );

        // main.ts follows the rename.
        let renamed_main = edited_main.replace("shared", "sharedValue");
        write_files(dir.path(), &[(main, &renamed_main)]);
        reindex_file(&mut kg, dir.path(), main, &renamed_main);

        assert_eq!(
            referencing_files(&kg, "sharedValue", "packages/lib/src/index.ts"),
            [main]
        );
        assert_eq!(
            without_ids(&kg),
            without_ids(&indexed_from_scratch(dir.path()))
        );
    }

    #[test]
    fn test_indexed_source_path() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("project");
        write_files(
            dir.path(),
            &[
                ("outside.py", ""),
                ("project/app/models.py", ""),
                ("project/README.md", ""),
                ("project/node_modules/lib/index.js", ""),
                ("project/generated/api.py", ""),
                ("project/.ignore", "generated/\n"),
            ],
        );
        let indexed = |path: &Path| indexed_source_path(&root, path);
        let models = Some("app/models.py".to_string());

        assert_eq!(indexed(Path::new("app/models.py")), models);
        assert_eq!(indexed(Path::new("./app/models.py")), models);
        assert_eq!(indexed(&root.join("app/models.py")), models);
        assert_eq!(indexed(&root.join("app/../app/models.py")), models);
        // A path through a symbolic link, like /tmp and /private/tmp on macOS.
        let canonical_root = root.canonicalize().unwrap();
        assert_eq!(indexed(&canonical_root.join("app/models.py")), models);
        assert_eq!(
            indexed_source_path(&canonical_root, &root.join("app/models.py")),
            models
        );

        for skipped in [
            "app/missing.py",
            "README.md",
            "node_modules/lib/index.js",
            "generated/api.py",
            "../outside.py",
        ] {
            assert_eq!(indexed(Path::new(skipped)), None, "{skipped}");
        }
        assert_eq!(indexed(&dir.path().join("outside.py")), None);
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

    #[test]
    fn test_bootstrap_links_uses_of_records_and_structs() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                ("Point.java", "record Point(int x, int y) {}\n"),
                (
                    "Plot.java",
                    "class Plot {\n    Point origin() { return new Point(0, 0); }\n}\n",
                ),
                (
                    "Shapes.cs",
                    "public struct Size\n{\n    public int Width;\n}\n\n\
                     public record Label(string Text);\n",
                ),
                (
                    "Canvas.cs",
                    "class Canvas\n{\n    int Area(Size size, Label label) => size.Width;\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        let uses_type = |file: &str| [(file.to_string(), "uses_type".to_string())];
        assert_eq!(references_to_entity(&kg, "Point"), uses_type("Plot.java"));
        assert_eq!(references_to_entity(&kg, "Size"), uses_type("Canvas.cs"));
        assert_eq!(references_to_entity(&kg, "Label"), uses_type("Canvas.cs"));
        assert_eq!(
            references_to_entity(&kg, "Size.Width"),
            [("Canvas.cs".to_string(), "reads".to_string())]
        );
    }

    /// `(file, relation)` pairs, as [`references_to_entity`] lists them.
    fn refs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(file, relation)| (file.to_string(), relation.to_string()))
            .collect()
    }

    #[test]
    fn test_bootstrap_java_calls_name_methods_not_fields() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "NamedEntity.java",
                    r#"
public class NamedEntity {
    private String name;

    public String getName() { return this.name; }
}
"#,
                ),
                // spring-petclinic: Spring's `view().name(...)` is not a use
                // of the only `name` in the project, a field.
                (
                    "VetController.java",
                    r#"
class VetController {
    String show(ModelAndView view) {
        return view.name("vets").toString();
    }
}
"#,
                ),
                // A builder method and the field it sets, declared first.
                (
                    "Options.java",
                    r#"
class Options {
    int size;

    Options size(int size) { this.size = size; return this; }

    Options grow() { return size(this.size + 1); }
}
"#,
                ),
                (
                    "Main.java",
                    "class Main {\n    Options options() { return new Options().size(3); }\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            referencing_files(&kg, "NamedEntity.name", "NamedEntity.java"),
            ["NamedEntity.java"]
        );
        // `size` names two definitions, so the call in Main.java, which is
        // outside their file, is not linked to either.
        assert_eq!(
            references_to_entity(&kg, "size"),
            refs(&[("Options.java", "calls")])
        );
        assert_eq!(
            references_to_entity(&kg, "Options.size"),
            refs(&[("Options.java", "reads"), ("Options.java", "writes")])
        );
    }

    #[test]
    fn test_bootstrap_csharp_types_and_calls_do_not_name_properties() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                // eShop: `Task.Delay(...)` is not a use of the only `Delay`
                // in the project, a property.
                (
                    "AnimationBase.cs",
                    "public class AnimationBase\n{\n    public uint Delay { get; set; }\n}\n",
                ),
                (
                    "Startup.cs",
                    "class Startup\n{\n    async Task Run()\n    {\n        await Task.Delay(100);\n    }\n}\n",
                ),
                // A property named after its type, declared before the type...
                (
                    "Models.cs",
                    "public class Holder\n{\n    public Basket Basket { get; set; }\n}\n\n\
                     public class Basket\n{\n}\n",
                ),
                // ...and one named after a library type.
                (
                    "BasketTests.cs",
                    "public class BasketTests\n{\n    public TestContext TestContext { get; set; }\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        assert!(references_to_entity(&kg, "AnimationBase.Delay").is_empty());
        assert_eq!(
            references_to_entity(&kg, "Basket"),
            refs(&[("Models.cs", "uses_type")])
        );
        assert!(references_to_entity(&kg, "Holder.Basket").is_empty());
        assert!(references_to_entity(&kg, "BasketTests.TestContext").is_empty());
    }

    #[test]
    fn test_bootstrap_python_references_prefer_the_kind_they_name() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "models.py",
                    r#"
class Client:
    json = None


class Response:
    def json(self):
        return {}

    @property
    def text(self):
        return ""


class Route:
    deprecated = False


class User:
    pass
"#,
                ),
                (
                    "app.py",
                    r#"
from models import Response, User


def fetch(response: Response):
    deprecated()
    user = User()
    return response.json(), response.text, user
"#,
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        // A method call names the method, not the attribute declared first.
        assert_eq!(
            references_to_entity(&kg, "json"),
            refs(&[("app.py", "calls")])
        );
        assert!(references_to_entity(&kg, "Client.json").is_empty());
        // A property is read like an attribute.
        assert_eq!(
            references_to_entity(&kg, "text"),
            refs(&[("app.py", "reads")])
        );
        // A plain call names a function or a class, not an attribute.
        assert!(references_to_entity(&kg, "Route.deprecated").is_empty());
        assert_eq!(
            references_to_entity(&kg, "User"),
            refs(&[("app.py", "calls"), ("app.py", "uses_type")])
        );
    }

    #[test]
    fn test_bootstrap_typescript_references_skip_definitions_they_cannot_name() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "retry.ts",
                    "export function withRetry() {}\n\n\
                     export function shape() {\n  const object = {};\n  return object;\n}\n",
                ),
                (
                    "client.ts",
                    r#"import { withRetry } from './retry';

interface Hooks {
  withRetry: () => void;
}

export function run(hooks: Hooks) {
  withRetry();
  hooks.withRetry();
  return z.object();
}
"#,
                ),
                ("trpc.ts", "export const initTRPC = { create() {} };\n"),
                (
                    "server.ts",
                    "import { initTRPC } from './trpc';\n\nconst t = initTRPC.create();\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        // The call names the imported function, not the property in its
        // own file...
        assert_eq!(
            references_to_entity(&kg, "withRetry"),
            refs(&[("client.ts", "calls"), ("client.ts", "uses_type")])
        );
        // ...and the method call names the property.
        assert_eq!(
            references_to_entity(&kg, "Hooks.withRetry"),
            refs(&[("client.ts", "calls")])
        );
        // Zod's `z.object()` is not a use of a constant declared in a
        // function of an imported file.
        assert!(references_to_entity(&kg, "object").is_empty());
        // An imported constant is still used where it is imported.
        assert_eq!(
            references_to_entity(&kg, "initTRPC"),
            refs(&[("server.ts", "uses_type")])
        );
    }

    #[test]
    fn test_bootstrap_rust_method_calls_name_methods_and_writes_name_fields() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[(
                "src/lib.rs",
                r#"
pub struct Config {
    line_number: bool,
}

pub struct Builder {
    config: Config,
}

impl Builder {
    pub fn line_number(&mut self, yes: bool) -> &mut Builder {
        self.config.line_number = yes;
        self
    }
}

pub fn build(b: &mut Builder) {
    b.line_number(true);
}
"#,
            )],
        );

        let kg = indexed_from_scratch(dir.path());

        assert_eq!(
            references_to_entity(&kg, "line_number"),
            refs(&[("src/lib.rs", "calls")])
        );
        assert_eq!(
            references_to_entity(&kg, "Config.line_number"),
            refs(&[("src/lib.rs", "writes")])
        );
    }

    #[test]
    fn test_bootstrap_go_type_uses_do_not_name_methods() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "chain.go",
                    r#"package chi

import "net/http"

type Middlewares []func(http.Handler) http.Handler

func (mws Middlewares) HandlerFunc(h http.HandlerFunc) http.Handler {
	return h
}
"#,
                ),
                (
                    "mux.go",
                    r#"package chi

import "net/http"

type Mux struct{}

func (mx *Mux) Get(pattern string, handlerFn http.HandlerFunc) {}

func (mx *Mux) Route(pattern string) {}

func (mx *Mux) Routes() []Route {
	return nil
}
"#,
                ),
                (
                    "tree.go",
                    "package chi\n\ntype Route struct {\n\tPattern string\n}\n",
                ),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        // chi: `http.HandlerFunc` is net/http's type, not chi's method.
        assert!(references_to_entity(&kg, "HandlerFunc").is_empty());
        // `[]Route` names a type, not the method `Route` in the same file.
        assert!(referencing_files(&kg, "Route", "mux.go").is_empty());
    }

    #[test]
    fn test_bootstrap_wildcard_import_names_module_level_definitions() {
        let dir = tempdir().unwrap();
        write_files(
            dir.path(),
            &[
                (
                    "pkg/_models.py",
                    r#"
TIMEOUT = 5


class Client:
    timeout = TIMEOUT

    def send(self):
        pass


def request():
    pass


def _helper():
    pass
"#,
                ),
                ("pkg/__init__.py", "from ._models import *\n"),
            ],
        );

        let kg = indexed_from_scratch(dir.path());

        let from_init = refs(&[("pkg/__init__.py", "uses_type")]);
        assert_eq!(references_to_entity(&kg, "TIMEOUT"), from_init);
        assert_eq!(references_to_entity(&kg, "Client"), from_init);
        assert_eq!(references_to_entity(&kg, "request"), from_init);
        // Members are reached through their class, and `_helper` is private.
        assert!(references_to_entity(&kg, "Client.timeout").is_empty());
        assert!(references_to_entity(&kg, "send").is_empty());
        assert!(references_to_entity(&kg, "_helper").is_empty());
    }
}
