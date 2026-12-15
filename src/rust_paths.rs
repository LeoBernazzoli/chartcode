//! Rust `use` paths, followed to the files of a Cargo project: through the
//! modules of the importing file's own crate (`use crate::a::b::Item`), and
//! into the other crates of the project (`use ignore::gitignore::Item`).

use std::collections::{HashMap, HashSet};
use std::path::Path;

/// The crates of the Cargo packages in a project, read from their
/// `Cargo.toml` files.
#[derive(Debug, Default)]
pub(crate) struct Crates {
    /// The library root file of each package, by the name that `use` paths
    /// give the crate: its `[lib] name`, else the package name, with `-` as
    /// `_`.
    libraries: HashMap<String, String>,
    /// The packages, by directory (`""` for the project root).
    packages: HashMap<String, Package>,
}

/// The targets of a Cargo package: each is a crate with its own root file.
#[derive(Debug, Default)]
struct Package {
    /// The root file of its library, if it has one.
    library: Option<String>,
    /// The root files of all its targets, library, binaries, tests,
    /// examples and benches, in path order.
    roots: Vec<String>,
}

impl Crates {
    /// Read the `Cargo.toml` of each directory of `files`, and of the
    /// directories above them. `files` are the project-relative paths of
    /// the indexed files, in the order they were indexed: if two packages
    /// give their library the same crate name, the first one keeps it.
    /// Targets whose root file is not indexed are left out.
    pub(crate) fn read<'a>(
        base_dir: &Path,
        files: impl IntoIterator<Item = &'a str>,
        all_files: &HashSet<String>,
    ) -> Self {
        let files: Vec<&str> = files.into_iter().collect();
        let mut crates = Crates::default();
        let mut checked_dirs: HashSet<&str> = HashSet::new();
        for file in &files {
            let mut dir = parent_dir(file);
            while checked_dirs.insert(dir) {
                crates.add_package(base_dir, dir, all_files);
                if dir.is_empty() {
                    break;
                }
                dir = parent_dir(dir);
            }
        }
        // The roots Cargo finds without being told: `src/main.rs`,
        // `tests/*.rs` and the like.
        for file in files {
            if let Some(package_dir) = crates.package_of(file)
                && is_default_target_root(file[package_dir.len()..].trim_start_matches('/'))
                && let Some(package) = crates.packages.get_mut(package_dir)
            {
                package.roots.push(file.to_string());
            }
        }
        for package in crates.packages.values_mut() {
            package.roots.sort_unstable();
            package.roots.dedup();
        }
        crates
    }

    /// Record the package whose `Cargo.toml` is in the directory `dir`, if
    /// there is one: a manifest with only a `[workspace]` is not a package.
    fn add_package(&mut self, base_dir: &Path, dir: &str, all_files: &HashSet<String>) {
        let Some(manifest) = std::fs::read_to_string(base_dir.join(dir).join("Cargo.toml"))
            .ok()
            .and_then(|content| content.parse::<toml::Table>().ok())
        else {
            return;
        };
        let Some(package_name) = manifest
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(|name| name.as_str())
        else {
            return;
        };
        let indexed = |path: &str| join_path(dir, path).filter(|file| all_files.contains(file));
        let mut package = Package::default();

        let lib = manifest.get("lib");
        let lib_setting = |key: &str| lib.and_then(|lib| lib.get(key)).and_then(|v| v.as_str());
        if let Some(root) = indexed(lib_setting("path").unwrap_or("src/lib.rs")) {
            let crate_name = lib_setting("name")
                .unwrap_or(package_name)
                .replace('-', "_");
            self.libraries.entry(crate_name).or_insert(root.clone());
            package.roots.push(root.clone());
            package.library = Some(root);
        }
        for kind in ["bin", "test", "example", "bench"] {
            let targets = manifest.get(kind).and_then(|targets| targets.as_array());
            let paths = targets
                .into_iter()
                .flatten()
                .filter_map(|target| target.get("path"));
            package
                .roots
                .extend(paths.filter_map(|path| path.as_str()).filter_map(indexed));
        }
        self.packages.insert(dir.to_string(), package);
    }

    /// The directory of the package that `file` belongs to: the closest
    /// directory above it with a package's `Cargo.toml`.
    fn package_of<'f>(&self, file: &'f str) -> Option<&'f str> {
        let mut dir = parent_dir(file);
        loop {
            if self.packages.contains_key(dir) {
                return Some(dir);
            }
            if dir.is_empty() {
                return None;
            }
            dir = parent_dir(dir);
        }
    }

    /// The root file of the crate that `file` belongs to: among the target
    /// roots of its package, the one in the closest directory above it.
    /// Where several roots share that directory, as `src/lib.rs` and
    /// `src/main.rs` do, `file` itself if it is one, else the library, else
    /// the first in path order.
    fn crate_root(&self, file: &str) -> Option<&str> {
        let package_dir = self.package_of(file)?;
        let package = &self.packages[package_dir];
        let mut dir = parent_dir(file);
        loop {
            let roots: Vec<&String> = package
                .roots
                .iter()
                .filter(|root| parent_dir(root) == dir)
                .collect();
            if let Some(&first) = roots.first() {
                let own = roots.iter().copied().find(|root| *root == file);
                let library = package.library.as_ref().filter(|lib| roots.contains(lib));
                return Some(own.or(library).unwrap_or(first));
            }
            if dir == package_dir {
                return None;
            }
            dir = parent_dir(dir);
        }
    }

    /// The file that the `use` path `path` names, from the importing file
    /// `file`: the deepest module file along the path (see
    /// [`deepest_module_file`]), walked from the root of the crate it
    /// starts with, `file`'s own for `crate`, or a crate of the project.
    /// `None` for a path that starts anywhere else, such as `self`,
    /// `super`, `std` or a module in scope, or `crate` in a file outside
    /// any package.
    pub(crate) fn resolve(
        &self,
        path: &[String],
        file: &str,
        all_files: &HashSet<String>,
    ) -> Option<String> {
        let (first, modules) = path.split_first()?;
        let root = match first.as_str() {
            "crate" => self.crate_root(file)?,
            crate_name => self.libraries.get(crate_name)?.as_str(),
        };
        Some(deepest_module_file(root, modules, all_files))
    }
}

/// Whether `path`, relative to the directory of a package, is where Cargo
/// looks for the root of a binary, test, example or bench by default.
fn is_default_target_root(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["src", "main.rs"] => true,
        ["src", "bin", file] | ["tests" | "examples" | "benches", file] => file.ends_with(".rs"),
        ["src", "bin", _, "main.rs"] | ["tests" | "examples" | "benches", _, "main.rs"] => true,
        _ => false,
    }
}

/// The deepest file along the module path `modules`, from the crate root
/// file `root`. Module `a` of a module whose files are in the directory
/// `dir` is `dir/a.rs` or `dir/a/mod.rs`, and its own modules are in
/// `dir/a`; the modules of a crate root are next to it. The walk stops at
/// the first name that is not a module file, such as the item a path
/// imports, an inline module, or a module with a `#[path]` attribute.
fn deepest_module_file(root: &str, modules: &[String], all_files: &HashSet<String>) -> String {
    let mut deepest = root.to_string();
    let mut dir = parent_dir(root).to_string();
    for module in modules {
        let module_dir = join_dir(&dir, module);
        let Some(module_file) = [format!("{module_dir}.rs"), format!("{module_dir}/mod.rs")]
            .into_iter()
            .find(|candidate| all_files.contains(candidate))
        else {
            break;
        };
        deepest = module_file;
        dir = module_dir;
    }
    deepest
}

/// A path that a Rust `use` declaration imports.
#[derive(Debug, PartialEq)]
pub(crate) struct UsePath {
    /// The names of the path, which ends at the module or the item it
    /// imports.
    pub(crate) names: Vec<String>,
    /// The name the path binds in the importing module: its alias or its
    /// last name. `None` for a glob (`*`) and for `as _`.
    pub(crate) binding: Option<String>,
    /// Whether the path ends in `*`, which imports every public item of
    /// the module it names.
    pub(crate) glob: bool,
}

/// The paths that the Rust `use` declaration `text` imports, or `None` if
/// `text` is not a `use` declaration.
///
/// Groups are expanded, and an alias, a leading `::`, a trailing `*` and a
/// trailing `self` are dropped, so that each path ends at the module or the
/// item it imports: `pub use crate::{a::X, b::{self, Y as Z}};` imports
/// `crate::a::X`, `crate::b` and `crate::b::Y`, which it binds to `X`, `b`
/// and `Z`.
pub(crate) fn use_paths(text: &str) -> Option<Vec<UsePath>> {
    let text = strip_comments(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let tree = strip_visibility(&text).strip_prefix("use")?;
    if !tree.starts_with([' ', ':', '{']) {
        return None;
    }
    let mut paths = Vec::new();
    expand_use_tree("", tree.trim_end_matches(';'), &mut paths);
    Some(paths)
}

/// Add the paths of the use tree `tree`, under the path `prefix`, to
/// `paths`. A group, `{...}`, can only end a tree.
fn expand_use_tree(prefix: &str, tree: &str, paths: &mut Vec<UsePath>) {
    let tree = tree.trim();
    if let (Some(open), Some(close)) = (tree.find('{'), tree.rfind('}'))
        && open < close
    {
        let group_prefix = format!("{prefix}{}", &tree[..open]);
        for subtree in split_outside_groups(&tree[open + 1..close]) {
            if !subtree.trim().is_empty() {
                expand_use_tree(&group_prefix, subtree, paths);
            }
        }
        return;
    }
    let path = format!("{prefix}{tree}");
    let (unaliased, alias) = match path.split_once(" as ") {
        Some((unaliased, alias)) => (unaliased, Some(alias.trim())),
        None => (path.as_str(), None),
    };
    let mut names: Vec<String> = unaliased
        .split("::")
        .map(|name| name.trim().trim_start_matches("r#").to_string())
        .filter(|name| !name.is_empty())
        .collect();
    let glob = names.last().is_some_and(|name| name == "*");
    if matches!(names.last().map(String::as_str), Some("*" | "self")) {
        names.pop();
    }
    let binding = match alias {
        Some("_") => None,
        Some(alias) => Some(alias.trim_start_matches("r#").to_string()),
        None if glob => None,
        None => names.last().cloned(),
    };
    if !names.is_empty() {
        paths.push(UsePath {
            names,
            binding,
            glob,
        });
    }
}

/// The parts of `list` between the commas that are not inside braces.
fn split_outside_groups(list: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0);
    for (i, c) in list.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&list[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&list[start..]);
    parts
}

/// `text` without a leading visibility: `pub`, `pub(crate)`, `pub(in a)`.
fn strip_visibility(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("pub") else {
        return text;
    };
    let rest = rest.trim_start();
    match rest.strip_prefix('(') {
        Some(restricted) => restricted
            .split_once(')')
            .map_or(rest, |(_, after)| after.trim_start()),
        None => rest,
    }
}

/// `text` without its `//` and `/* */` comments. A `use` declaration has
/// no string literals, so every `/` starts a comment.
fn strip_comments(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('/', Some('/')) => {
                chars.by_ref().find(|&c| c == '\n');
                stripped.push('\n');
            }
            ('/', Some('*')) => {
                chars.next();
                let mut previous = ' ';
                chars.by_ref().find(|&c| {
                    let closes = previous == '*' && c == '/';
                    previous = c;
                    closes
                });
                stripped.push(' ');
            }
            _ => stripped.push(c),
        }
    }
    stripped
}

/// The directory of `path`: `a/b` for `a/b/c.rs`, `` for `c.rs`.
fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `name` in the directory `dir`.
fn join_dir(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

/// The project-relative path of `path`, relative to the directory `dir`,
/// with `.` and `..` resolved. `None` if it climbs above the project root.
fn join_path(dir: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};

    /// The paths of a `use` declaration, as `a::b::c`.
    fn joined_paths(text: &str) -> Option<Vec<String>> {
        use_paths(text).map(|paths| paths.iter().map(|path| path.names.join("::")).collect())
    }

    #[test]
    fn test_use_paths_bind_the_alias_or_the_last_name() {
        let bindings = |text| -> Vec<Option<String>> {
            let paths = use_paths(text).unwrap();
            paths.into_iter().map(|path| path.binding).collect()
        };
        let named = |names: &[&str]| -> Vec<Option<String>> {
            names.iter().map(|name| Some(name.to_string())).collect()
        };
        assert_eq!(
            bindings("use crate::{a::X, b::{self, Y as Z}, r#type::Kind};"),
            named(&["X", "b", "Z", "Kind"])
        );
        assert_eq!(
            bindings("use std::io::{self as stdio, Write as _};"),
            [Some("stdio".to_string()), None]
        );
        assert_eq!(bindings("use super::*;"), [None]);
        let globs = |text| -> Vec<bool> {
            let paths = use_paths(text).unwrap();
            paths.into_iter().map(|path| path.glob).collect()
        };
        assert_eq!(globs("use super::{*, a::X, b::*};"), [true, false, true]);
        assert_eq!(globs("use std::io::Write as _;"), [false]);
    }

    #[test]
    fn test_use_paths() {
        let cases: [(&str, &[&str]); 10] = [
            ("use crate::model::Node;", &["crate::model::Node"]),
            (
                "pub use crate::walk::{WalkBuilder, WalkState};",
                &["crate::walk::WalkBuilder", "crate::walk::WalkState"],
            ),
            (
                "pub(crate) use self::inner::Item as Alias;",
                &["self::inner::Item"],
            ),
            (
                "pub(in crate::a) use super::b::{c::{D, E as _}, F};",
                &["super::b::c::D", "super::b::c::E", "super::b::F"],
            ),
            (
                "use crate::{a::X, b::{self, Y as Z}, c::*};",
                &["crate::a::X", "crate::b", "crate::b::Y", "crate::c"],
            ),
            (
                "use crate::{\n    a::X, // the first\n    /* the second */ b::Y,\n};",
                &["crate::a::X", "crate::b::Y"],
            ),
            ("use ::std::fmt;", &["std::fmt"]),
            ("use r#type::Kind;", &["type::Kind"]),
            ("use super::*;", &["super"]),
            (
                "use {grep_matcher::Matcher, ignore};",
                &["grep_matcher::Matcher", "ignore"],
            ),
        ];
        for (text, expected) in cases {
            let expected: Vec<String> = expected.iter().map(|path| path.to_string()).collect();
            assert_eq!(joined_paths(text), Some(expected), "{text}");
        }
        for text in [
            "import os",
            "from models import User",
            "using System.Text;",
            "useful();",
        ] {
            assert_eq!(use_paths(text), None, "{text}");
        }
    }

    const ROOT_MANIFEST: &str = r#"
[workspace]
members = ["crates/*"]

[package]
name = "ripgrep"

[[bin]]
name = "rg"
path = "crates/core/main.rs"

[[test]]
name = "integration"
path = "tests/tests.rs"
"#;

    /// A workspace laid out like ripgrep's, read as [`Crates`], with the
    /// set of its source files.
    fn ripgrep_like_workspace() -> (TempDir, HashSet<String>, Crates) {
        let manifests = [
            ("Cargo.toml", ROOT_MANIFEST),
            ("crates/ignore/Cargo.toml", "[package]\nname = \"ignore\"\n"),
            (
                "crates/matcher/Cargo.toml",
                "[package]\nname = \"grep-matcher\"\n",
            ),
            (
                "crates/short/Cargo.toml",
                "[package]\nname = \"long-name\"\n\n[lib]\nname = \"short\"\npath = \"lib.rs\"\n",
            ),
            ("crates/broken/Cargo.toml", "[package\nname = \"broken\"\n"),
            ("crates/cli/Cargo.toml", "[package]\nname = \"cli\"\n"),
        ];
        let sources = [
            "build.rs",
            "crates/broken/src/lib.rs",
            "crates/cli/src/main.rs",
            "crates/core/flags/defs.rs",
            "crates/core/flags/mod.rs",
            "crates/core/main.rs",
            "crates/ignore/examples/walk.rs",
            "crates/ignore/src/gitignore.rs",
            "crates/ignore/src/lib.rs",
            "crates/ignore/src/walk.rs",
            "crates/ignore/src/walk/dir.rs",
            "crates/ignore/tests/gitignore_skip_bom.rs",
            "crates/matcher/src/lib.rs",
            "crates/short/lib.rs",
            "scripts/standalone.rs",
            "tests/feature.rs",
            "tests/tests.rs",
            "tests/util.rs",
        ];
        let dir = tempdir().unwrap();
        let empty_sources = sources.iter().map(|&path| (path, ""));
        for (path, content) in manifests.into_iter().chain(empty_sources) {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let files: HashSet<String> = sources.iter().map(|path| path.to_string()).collect();
        let crates = Crates::read(dir.path(), sources, &files);
        (dir, files, crates)
    }

    #[test]
    fn test_crates_read_library_names_and_roots() {
        let (_dir, _files, crates) = ripgrep_like_workspace();
        let mut libraries: Vec<(&str, &str)> = crates
            .libraries
            .iter()
            .map(|(name, root)| (name.as_str(), root.as_str()))
            .collect();
        libraries.sort_unstable();
        // `grep-matcher` is `grep_matcher` in code; the root package has
        // binaries only; the broken manifest is skipped.
        assert_eq!(
            libraries,
            [
                ("grep_matcher", "crates/matcher/src/lib.rs"),
                ("ignore", "crates/ignore/src/lib.rs"),
                ("short", "crates/short/lib.rs"),
            ]
        );
    }

    #[test]
    fn test_crate_root_is_the_closest_target_root_of_the_package() {
        let (_dir, _files, crates) = ripgrep_like_workspace();
        let cases = [
            // A `[[bin]]` path outside `src`.
            ("crates/core/flags/defs.rs", Some("crates/core/main.rs")),
            ("crates/core/main.rs", Some("crates/core/main.rs")),
            // Each file in `tests` and `examples` is a crate root.
            ("tests/util.rs", Some("tests/util.rs")),
            (
                "crates/ignore/tests/gitignore_skip_bom.rs",
                Some("crates/ignore/tests/gitignore_skip_bom.rs"),
            ),
            (
                "crates/ignore/src/walk/dir.rs",
                Some("crates/ignore/src/lib.rs"),
            ),
            ("crates/cli/src/main.rs", Some("crates/cli/src/main.rs")),
            // In a package, but in no target's directory.
            ("build.rs", None),
            ("scripts/standalone.rs", None),
        ];
        for (file, root) in cases {
            assert_eq!(crates.crate_root(file), root, "{file}");
        }
    }

    #[test]
    fn test_resolve_walks_modules_from_the_crate_root() {
        let (_dir, files, crates) = ripgrep_like_workspace();
        let resolve = |path: &str, from: &str| {
            let path: Vec<String> = path.split("::").map(String::from).collect();
            crates.resolve(&path, from, &files)
        };
        let cases = [
            // Into another crate, to the module that defines the item.
            (
                "ignore::gitignore::GitignoreBuilder",
                "crates/ignore/tests/gitignore_skip_bom.rs",
                Some("crates/ignore/src/gitignore.rs"),
            ),
            (
                "grep_matcher::Matcher",
                "crates/core/main.rs",
                Some("crates/matcher/src/lib.rs"),
            ),
            (
                "short::Item",
                "crates/core/main.rs",
                Some("crates/short/lib.rs"),
            ),
            // Through `mod.rs` files and through `walk.rs` + `walk/`.
            (
                "crate::flags::defs::Flag",
                "crates/core/main.rs",
                Some("crates/core/flags/defs.rs"),
            ),
            (
                "crate::flags::Mode",
                "crates/core/flags/defs.rs",
                Some("crates/core/flags/mod.rs"),
            ),
            (
                "crate::walk::dir::DirEntry",
                "crates/ignore/src/gitignore.rs",
                Some("crates/ignore/src/walk/dir.rs"),
            ),
            (
                "ignore::walk::WalkBuilder",
                "crates/core/main.rs",
                Some("crates/ignore/src/walk.rs"),
            ),
            // An item of the crate root.
            (
                "crate::Error",
                "crates/ignore/src/gitignore.rs",
                Some("crates/ignore/src/lib.rs"),
            ),
            (
                "crate::util::Dir",
                "tests/feature.rs",
                Some("tests/util.rs"),
            ),
            // Paths that do not start at a known crate.
            ("self::util::Dir", "tests/tests.rs", None),
            ("super::defs::Flag", "crates/core/flags/mod.rs", None),
            ("std::fmt::Display", "crates/core/main.rs", None),
            ("broken::Item", "crates/core/main.rs", None),
            ("crate::util::Dir", "scripts/standalone.rs", None),
        ];
        for (path, from, expected) in cases {
            assert_eq!(
                resolve(path, from).as_deref(),
                expected,
                "{path} from {from}"
            );
        }
    }

    #[test]
    fn test_join_path() {
        assert_eq!(
            join_path("crates/a", "src/lib.rs").as_deref(),
            Some("crates/a/src/lib.rs")
        );
        assert_eq!(join_path("", "./src/lib.rs").as_deref(), Some("src/lib.rs"));
        assert_eq!(
            join_path("crates/a", "../b/lib.rs").as_deref(),
            Some("crates/b/lib.rs")
        );
        assert_eq!(join_path("", "../lib.rs"), None);
    }
}
