# Chartcode

[![CI](https://github.com/LeoBernazzoli/chartcode/actions/workflows/ci.yml/badge.svg)](https://github.com/LeoBernazzoli/chartcode/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache%202.0-blue)](LICENSE)

**Show your AI coding agent what an edit will break, before it makes the edit.**

Chartcode indexes a codebase into a dependency graph with tree-sitter and
plugs into Claude Code. Before every edit, the agent sees which files
depend on the code it is about to change. Everything runs locally and
deterministically, with no LLM calls and no network.

```text
$ chartcode impact password_hash
## Impact: User.password_hash

**References (4):**
- ← **app/auth.py** (reads) [File] in app/auth.py
- ← **app/auth.py** (writes) [File] in app/auth.py
- ← **app/models.py** (writes) [File] in app/models.py
- ← **tests/test_auth.py** (reads) [File] in tests/test_auth.py
```

## The problem

AI coding agents break things. Not because they're bad at writing code,
but because they're blind.

They don't know that the function they're renaming is called from 14 other
files. They don't know that the field they're deleting is read by a
component on the other side of the codebase. They see the file in front of
them, plus whatever they thought to search for, and they edit in the dark.
You find out when the tests fail, or in production.

Chartcode gives the agent the map: every definition in the project, every
file that uses it, and a short warning in its context whenever an edit
touches something other code depends on.

## How it works

```mermaid
flowchart LR
    A[Source files] -->|tree-sitter| B[Definitions and references]
    B -->|import-aware resolution| C[(knowledge.kg)]
    C --> D[".claude/rules/*.md"]
    C --> E[PreToolUse hook]
    F[Claude Code] -->|Edit / Write| E
    E -->|impact report| F
```

1. **Index.** `chartcode init` parses every Python, TypeScript, JavaScript,
   Go, Java, Rust and C# file with tree-sitter. Definitions (classes,
   records, structs, functions, methods, fields, ...) become nodes.
   References (calls, field reads and writes, type uses, keyword arguments,
   imports) become edges from the file that contains them. A reference
   links only to a definition of a kind it can name: a call names a
   function, method or class, not a field, and a type use names a type,
   not a property named after it. It is resolved in the closest scope that
   has such a definition: the same file, then the files it imports (in
   Python, TypeScript, JavaScript and Rust, including monorepo package
   names, the crates of a Cargo workspace and one level of re-exports),
   then the whole project, but only if the name has at least four
   characters and is defined exactly once there. Within a scope, the
   likeliest kind wins: `response.json()` names a method `json` rather than
   an attribute `json`. A Python name read through a module, such as
   `u.slugify()` after `import app.utils as u`, is looked up only in that
   module and in what it imports from other project modules, followed
   through each module that re-exports it in turn; through a module
   outside the project, such as `np.zeros()`, it links nowhere.
   Anything still ambiguous stays unlinked rather than guessed. An import
   that several files could satisfy, such as two `utils.py`, goes to the
   one nearest the importing file, and files are read in name order, so
   indexing the same commit twice gives the same graph. A Python import of
   a standard-library module, such as `import logging`, does not go to a
   project file like `utils/logging.py`. Indexing tRPC (940 files) takes
   about half a second on an Apple M6.
2. **Rules.** `init` also writes `.claude/rules/`: a project map and the
   recorded decisions, which load in every session, and a rule for each
   source file with more than three definitions, listing how often each one
   is referenced. Claude Code loads a file's rule when it works on that file.
3. **Impact before edits.** The plugin's PreToolUse hook sends every
   Edit/Write call to `chartcode impact-from-diff`. It finds the definitions
   named in the replaced text and adds a short report to Claude's context,
   in about 10 ms on the tRPC graph. It stays silent when nothing else
   depends on the edit.
4. **Re-index after edits.** After every Edit/Write call, the PostToolUse
   hook runs `chartcode reindex` on the file, in about 30 ms on the tRPC
   graph. The file's definitions and references are replaced, and its
   references are resolved the same way `init` resolves them. Definitions
   that are still there keep the references other files make to them, and
   the decisions linked to them.

The same graph stores decisions and error resolutions (`/chartcode:decide`,
`chartcode reconcile`). Re-running `chartcode init` rebuilds the code
graph and keeps them.

What the resolver handles:

- Cross-file field access: `user.password_hash` in `auth.py` is a read of `User.password_hash` in `models.py`
- Keyword-argument writes: `User(password_hash=...)`
- Kinds of definition: Spring's `view().name(...)` is not a call of a field `name`, and in `public Basket Basket { get; set; }` the type `Basket` is not the property
- Module imports, also with aliases or several modules at once: `import torch.nn.functional as F`, `import os, app.utils`
- Python names read through the module an import binds: `F.relu(x)`, `app.utils.slugify(...)`, `plt.subplots()` after `from matplotlib import pyplot as plt`, and through a package's submodules, `mpl.colors.to_rgb(...)` after `import matplotlib as mpl`
- Python names that modules re-export from one another, up to eight times: `torch.nn.Module` is defined in `torch/nn/modules/module.py`, which `torch/nn/modules/__init__.py` imports it from, and `torch/nn/__init__.py` imports `*` from there
- Named and wildcard imports: `from models import User`, `from ._exceptions import *`
- Submodules imported from a package, only from its directory: `from app import views` loads `app/views.py`, and so does `from . import views` in `app/`, also without an `__init__.py`
- Relative imports, also from parent directories: `from ..models import User`, `import { helper } from '../utils'`
- Import paths with an extension, including the `.js` name of a TypeScript file: `import { db } from './db.js'` loads `db.ts`
- Monorepo package imports: `import { TRPCError } from '@trpc/server'`
- Rust `use` paths, module by module, also into the other crates of a Cargo workspace: `use crate::flags::defs::Flag`, `use ignore::gitignore::{Gitignore, GitignoreBuilder}`
- Rust method calls by the types a file names: `set.is_empty()` links to `GlobSet::is_empty` only in a file that names `GlobSet`, in a `use`, a type or its own definitions, so `v.is_empty()` on a `Vec` elsewhere does not
- Rust names from outside the project: after `use std::fmt::Debug`, `Debug` does not link to a project struct `Debug`
- Rust privacy: a field without `pub` links only from its own module and the modules below it
- Re-exports one level deep (A imports B, which re-exports from C)
- TypeScript export specifiers: `export { TRPCError }`

## Quickstart

You need a Rust toolchain ([rustup](https://rustup.rs)).

```bash
git clone https://github.com/LeoBernazzoli/chartcode
cd chartcode
cargo install --path .
```

Try it on the example project, a few Python files around a `User` model:

```bash
cd examples/python-auth
chartcode init
chartcode impact password_hash
```

This writes `knowledge.kg` and `.claude/rules/` and prints the report shown
at the top of this page. To see what the hook adds before Claude edits
`models.py`, send it a tool call:

```bash
echo '{"tool_input": {"file_path": "app/models.py", "old_string": "self.password_hash = password_hash"}}' | chartcode impact-from-diff
```

The response is hook JSON whose `additionalContext` reads:

```text
⚠️ IMPACT: User.password_hash
REFERENCES: 4 in 3 files
PATTERNS:
  2x reads .User.password_hash — app/auth.py, tests/test_auth.py
  2x writes .User.password_hash — app/auth.py, app/models.py
```

`chartcode help` lists every command. The graph lives in `./knowledge.kg`
unless you set `CHARTCODE_KG`.

### In Claude Code

```text
/plugin marketplace add LeoBernazzoli/chartcode
/plugin install chartcode
/chartcode:start
```

The plugin uses the `chartcode` on your `PATH`, or downloads the binary for
your platform from the latest GitHub release. `/chartcode:start` runs
`chartcode init` in your project. From then on, the PreToolUse hook reports
the impact of each edit.

## Accuracy

`chartcode accuracy-bench` clones open-source repositories at pinned commits
([`benchmarks/repos.toml`](benchmarks/repos.toml)). For one entity per case,
it compares the files Chartcode reports as referencing the entity with the
expected file list in [`benchmarks/cases/`](benchmarks/cases). Scores are
counted per file.

| Repository | Language | Entity | Expected files | Found | False positives |
|---|---|---|---:|---:|---:|
| go-chi/chi | Go | `ChainHandler` | 2 | 2 | 0 |
| fastapi/fastapi | Python | `Depends` | 123 | 123 | 0 |
| encode/httpx | Python | `TimeoutException` | 4 | 4 | 0 |
| BurntSushi/ripgrep | Rust | `SearchMode` | 3 | 3 | 0 |
| spring-projects/spring-petclinic | Java | `OwnerRepository` | 7 | 7 | 0 |
| trpc/trpc | TypeScript | `initTRPC` | 173 | 173 | 0 |
| trpc/trpc | TypeScript | `TRPCError` | 56 | 56 | 0 |

All seven cases currently score precision and recall 1.0. Seven entities
picked by the author are a small sample, so read this as a regression suite
rather than a general accuracy figure. CI runs it on every push with
`--min-precision 1 --min-recall 1`, so the `accuracy benchmark` job fails
if any case reports a file that is not in its expected list or misses one
that is. To run it locally:

```bash
chartcode accuracy-bench   # clones into .chartcode/benchmarks/repos
chartcode accuracy-bench --min-precision 1 --min-recall 1   # exits 1 if a case scores lower
```

## Tests

```bash
cargo test
```

The suite covers:

- the tree-sitter extractors for each language;
- the graph, reference resolution, re-indexing after edits, impact reports
  and rule generation;
- end-to-end CLI runs on a temporary project;
- a check that every `chartcode` command the plugin runs exists.

CI ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)) also runs
`cargo fmt --check`, `cargo clippy --all-targets --all-features -- -D warnings`
and the accuracy benchmark.

## Limitations

- **Static, name-based resolution.** There is no type inference.
  Calls through traits, interfaces or dynamic dispatch, reflection, macros
  and generated code can be missed. Rust paths such as `Edge::new()` and
  Java or C# static calls such as `Widget.create()` do not count as uses
  of `Edge` or `Widget`. If the project defines a name more than once and
  none of the definitions is in scope, no edge is created, even if only
  one of them is of a kind the reference can name. If several are in
  scope, the reference links only to one of the likeliest kind, the first
  in path order, except that in the files a Rust file imports, it links
  to none. Java, C# and Go imports are not followed, so in those
  languages only the same file is in scope: in C#, a property
  `public Basket Basket { get; set; }` leaves the uses of the class
  `Basket` in other files unlinked. Rust `use` paths are followed through
  module files, but not through `#[path]` attributes, `extern crate`
  aliases or renamed dependencies.
- **Rust method calls need a named type.** A method call links only to a
  method of a type the file names: in a `use`, a type, a module it
  imports with `*`, or its own definitions. A call on a value whose type
  the file never names stays unlinked, as in
  `ignore::types::TypesBuilder::new().negate(..)`, on a function's return
  value or through a type alias. Types are compared by name alone, and
  the type before `::` is not recorded: in a file that names `GlobSet`,
  `PartialErrorBuilder::default()` links to `GlobSet::default`, and in a
  file that names its own `Error`, `.kind()` can link to the `Error::kind`
  of another crate. A method call also links to a trait's provided method
  of the same name, whatever the type it is called on. `Graph::new()` and
  `Node::new()` are both calls to `new`, so in a file that imports both
  types, neither is linked.
- **Python names through modules.** A name read through a module, such
  as `torch.nn.Module`, links only to a definition that the module has:
  its own, or one it imports from another project module, followed
  through at most eight re-exports. A `*` import is taken to import every
  public name, whatever `__all__` says. A name that no module on the way
  defines is not linked, such as one that a compiled extension provides
  (`torch.float32`) or that the code sets at run time. A module that the
  code loads at run time, such as `importlib.import_module(...)`, or
  passes around as a value is not known to be a module, so a name read
  through it is looked up in the usual scopes instead.
- **Project-wide matches can be wrong.** The last resolution step links
  any use of a name with a single definition in the project, of a kind
  the use can name, even where the code means a library member of the
  same name. In spring-petclinic, Testcontainers'
  `DockerImageName.parse(...)` links to the method `PetTypeFormatter.parse`.
- **Kinds follow the syntax.** In Java and C#, a call links only to a
  method, so a C# call through a delegate property is not linked. In
  TypeScript and JavaScript, a member access does not link to a `const`,
  so a call through a namespace import to an exported `const` function
  (`utils.helper()`) is not linked. In Go, a field selector does not name
  a type, so the embedded field in `w.basicWriter.Header()` is not a use
  of the type `basicWriter`.
- **File-level answers.** The graph records which files reference a
  definition, not on which lines.
- **In Rust, Go and TypeScript, a type's own file counts as a use of it**,
  because the type's name appears in its definition.
- **Python fields come from the class body and `__init__`.** A class's
  fields are the names its body declares (`role: str = "member"`) and the
  attributes its `__init__` assigns (`self.password_hash = ...`). An
  attribute first set in another method, such as a cache filled on first
  use, is not indexed, and parameters are not fields:
  `Client(timeout=5)` writes `Client.timeout` only if the class has that
  attribute.
- **Edits during a session.** After an edit, the PostToolUse hook indexes
  the edited file again, but does not resolve the references of other
  files again. If an edit adds a definition, or changes which definition a
  name resolves to, the files that already use the name are updated only
  when they are edited too, or when `chartcode init` runs again. Changes
  made outside Claude's Edit and Write tools, such as deleting files or
  switching branches, also need `chartcode init`.
- **Large projects.** The project map lists every file, and Claude loads it
  in every session.
- **Small benchmark.** It has seven cases, none in JavaScript or C#.

## Repository layout

| Path | Contents |
|---|---|
| `src/` | Library and the `chartcode` CLI (`main.rs`) |
| `plugin/` | Claude Code plugin: hooks, skills and the `kg-extractor` agent |
| `benchmarks/` | Pinned repositories and expected files for `accuracy-bench` |
| `examples/` | Sample project used in the quickstart |
| `tests/` | Integration, CLI and plugin tests |

Optional PyO3 bindings for the graph API live in `src/python.rs`, behind
the `python` feature. They build against Python 3.7 to 3.13.

## License

Apache-2.0. See [LICENSE](LICENSE).
