use std::collections::{HashMap, HashSet};
use tree_sitter::{Language, Parser};

/// Detect language from file extension and parse accordingly.
/// Returns (entities, references). Works for Rust, Python, TypeScript, JavaScript, Go, Java, C#.
pub fn parse_file(source: &str, file_path: &str) -> (Vec<CodeEntity>, Vec<CodeReference>) {
    match language_of(file_path) {
        Some(style) => parse_with_style(source, file_path, style),
        None => (Vec::new(), Vec::new()),
    }
}

/// The language of the source file at `file_path`, from its extension, if
/// it is one that [`parse_file`] parses.
pub fn language_of(file_path: &str) -> Option<LangStyle> {
    let ext = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    match ext {
        "rs" => Some(LangStyle::Rust),
        "py" => Some(LangStyle::Python),
        "ts" | "tsx" => Some(LangStyle::TypeScript),
        "js" | "jsx" => Some(LangStyle::JavaScript),
        "go" => Some(LangStyle::Go),
        "java" => Some(LangStyle::Java),
        "cs" => Some(LangStyle::CSharp),
        _ => None,
    }
}

/// A language that [`parse_file`] parses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LangStyle {
    Rust,
    Python,
    TypeScript,
    JavaScript,
    Go,
    Java,
    CSharp,
}

impl LangStyle {
    /// The tree-sitter grammar of the language.
    fn grammar(self) -> Language {
        match self {
            LangStyle::Rust => tree_sitter_rust::LANGUAGE.into(),
            LangStyle::Python => tree_sitter_python::LANGUAGE.into(),
            LangStyle::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            LangStyle::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            LangStyle::Go => tree_sitter_go::LANGUAGE.into(),
            LangStyle::Java => tree_sitter_java::LANGUAGE.into(),
            LangStyle::CSharp => tree_sitter_c_sharp::LANGUAGE.into(),
        }
    }
}

/// Parse `source` as `style` source code.
fn parse_with_style(
    source: &str,
    file_path: &str,
    style: LangStyle,
) -> (Vec<CodeEntity>, Vec<CodeReference>) {
    let mut parser = Parser::new();
    parser
        .set_language(&style.grammar())
        .expect("Error loading grammar");

    let tree = match parser.parse(source, None) {
        Some(t) => t,
        None => return (Vec::new(), Vec::new()),
    };

    let root = tree.root_node();
    let bytes = source.as_bytes();
    let mut entities = Vec::new();
    let mut references = Vec::new();

    extract_generic(
        &root,
        bytes,
        file_path,
        &mut entities,
        &mut references,
        style,
        Scope::default(),
    );
    add_base_classes(&root, bytes, style, &mut references);

    (entities, references)
}

/// What [`extract_generic`] knows of the code around a node.
#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    /// The type that the node is a member of: the type of a Rust `impl`
    /// block, or the class or similar type whose body the node is in.
    parent_type: Option<&'a str>,
    /// In a method: its receiver, also in the functions nested in the
    /// method that see it (see [`receiver_within`]).
    receiver: Option<Receiver<'a>>,
}

/// The receiver of a method, and the class of the method. In Python, a
/// parameter names the receiver: the first one, `self`, or `cls` in a
/// class method. TypeScript, JavaScript, Java and C# name it `this`.
#[derive(Clone, Copy)]
struct Receiver<'a> {
    /// The parameter, or the keyword, that names the receiver.
    name: &'a str,
    class: &'a str,
}

/// The receiver that the keyword `this` names in the body of `class`, a
/// class or similar type declaration.
fn this_receiver<'a>(class: &tree_sitter::Node, source: &'a [u8]) -> Option<Receiver<'a>> {
    Some(Receiver {
        name: "this",
        class: node_text(&class.child_by_field_name("name")?, source),
    })
}

/// Universal AST walker — extracts entities and references for any supported language.
fn extract_generic(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    entities: &mut Vec<CodeEntity>,
    refs: &mut Vec<CodeReference>,
    style: LangStyle,
    scope: Scope,
) {
    let kind = node.kind();
    let parent_type = scope.parent_type;

    // ── ENTITY EXTRACTION ──
    match style {
        LangStyle::Rust => extract_rust_item(node, source, file, entities, parent_type),
        _ => extract_entity_universal(node, source, file, entities, style, parent_type),
    }
    if matches!(style, LangStyle::Python) && kind == "class_definition" {
        extract_python_instance_attributes(node, source, file, entities);
    }

    // ── REFERENCE EXTRACTION ──
    // Java and C# name the parts of calls and member accesses differently
    // from the other grammars, and C# has no `type_identifier`, so each
    // has its own extractor.
    match style {
        LangStyle::Java => extract_java_refs(node, source, file, refs, scope.receiver),
        LangStyle::CSharp => extract_csharp_refs(node, source, file, refs, scope.receiver),
        _ => extract_ref_universal(node, source, file, refs, style, scope.receiver),
    }

    // ── RECURSE ──
    // For Rust impl blocks, pass the type name as parent context
    let new_parent = if matches!(style, LangStyle::Rust) && kind == "impl_item" {
        let type_name = node
            .child_by_field_name("type")
            .map(|n| node_text(&n, source).to_string());
        // Recurse into impl body with type context
        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            for child in body.children(&mut cursor) {
                extract_generic(
                    &child,
                    source,
                    file,
                    entities,
                    refs,
                    style,
                    Scope {
                        parent_type: type_name.as_deref(),
                        receiver: None,
                    },
                );
            }
        }
        return; // Don't recurse normally for impl_item
    } else if is_class_like(kind, style) {
        Some(get_name(node, source))
    } else {
        parent_type.map(|s| s.to_string())
    };
    let inner = Scope {
        parent_type: new_parent.as_deref(),
        receiver: receiver_within(node, source, style, scope.receiver),
    };

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        extract_generic(&child, source, file, entities, refs, style, inner);
    }
}

fn is_class_like(kind: &str, style: LangStyle) -> bool {
    match style {
        LangStyle::Python => kind == "class_definition",
        LangStyle::TypeScript | LangStyle::JavaScript => {
            kind == "class_declaration"
                || kind == "abstract_class_declaration"
                || kind == "interface_declaration"
                || kind == "enum_declaration"
        }
        LangStyle::Java => {
            kind == "class_declaration"
                || kind == "interface_declaration"
                || kind == "enum_declaration"
                || kind == "record_declaration"
        }
        LangStyle::CSharp => {
            kind == "class_declaration"
                || kind == "interface_declaration"
                || kind == "enum_declaration"
                || kind == "record_declaration"
                || kind == "struct_declaration"
        }
        LangStyle::Go => kind == "type_declaration",
        LangStyle::Rust => false,
    }
}

fn get_name(node: &tree_sitter::Node, source: &[u8]) -> String {
    node.child_by_field_name("name")
        .map(|n| node_text(&n, source).to_string())
        .unwrap_or_default()
}

/// Extract entities for Python, TS, JS, Go, Java, C#
fn extract_entity_universal(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    entities: &mut Vec<CodeEntity>,
    style: LangStyle,
    parent_type: Option<&str>,
) {
    let kind = node.kind();

    let (entity_type, should_extract) = match style {
        LangStyle::Python => match kind {
            "function_definition" => {
                if parent_type.is_some() {
                    ("Method", true)
                } else {
                    ("Function", true)
                }
            }
            "class_definition" => ("Struct", true),
            "import_statement" | "import_from_statement" => ("Import", true),
            // Class/module-level assignments: MAX_RETRIES = 3, API_KEY = "secret"
            "expression_statement" => {
                // Only extract if direct child of class_body or module (not inside a function)
                let parent_kind = node.parent().map(|p| p.kind()).unwrap_or("");
                let is_class_or_module_level = parent_kind == "block" && {
                    // Check grandparent: should be class_definition or module
                    node.parent()
                        .and_then(|p| p.parent())
                        .map(|gp| gp.kind() == "class_definition" || gp.kind() == "module")
                        .unwrap_or(false)
                } || parent_kind == "module";

                if !is_class_or_module_level {
                    ("", false) // Skip assignments inside methods
                } else {
                    let first_child = node.child(0);
                    if let Some(child) = first_child {
                        if child.kind() == "assignment" {
                            // Skip self.x = ... assignments
                            let left = child
                                .child_by_field_name("left")
                                .map(|n| node_text(&n, source))
                                .unwrap_or("");
                            if left.starts_with("self.") {
                                ("", false)
                            } else if parent_type.is_some() {
                                ("Field", true)
                            } else {
                                ("Const", true)
                            }
                        } else if child.kind() == "type" {
                            ("Field", true)
                        } else {
                            ("", false)
                        }
                    } else {
                        ("", false)
                    }
                }
            }
            _ => ("", false),
        },
        LangStyle::TypeScript | LangStyle::JavaScript => match kind {
            "function_declaration" => ("Function", true),
            "method_definition" => ("Method", true),
            "class_declaration" | "abstract_class_declaration" => ("Struct", true),
            "import_statement" => ("Import", true),
            "interface_declaration" => ("Trait", true),
            "enum_declaration" => ("Enum", true),
            "type_alias_declaration" => ("Struct", true),
            // Class fields: private db: Database, public timeout: number
            "public_field_definition" | "field_definition" => ("Field", true),
            // Enum members: Active = "active"
            // (handled via parent enum, but we can extract individual members)
            "lexical_declaration" => {
                // const at top level or class level
                let text = node_text(node, source);
                if text.starts_with("const") {
                    ("Const", true)
                } else {
                    ("", false)
                }
            }
            // Interface properties: id: number, name: string
            "property_signature" => {
                if parent_type.is_some() {
                    ("Field", true)
                } else {
                    ("", false)
                }
            }
            // Enum members: Active = "active"
            "enum_assignment" => {
                if parent_type.is_some() {
                    ("Field", true) // enum variant as field
                } else {
                    ("", false)
                }
            }
            "export_statement" => {
                // Check if it exports a function/class declaration
                // Skip — the child declaration will be caught
                ("", false)
            }
            _ => ("", false),
        },
        LangStyle::Go => match kind {
            "function_declaration" => ("Function", true),
            "method_declaration" => ("Method", true),
            "type_spec" => ("Struct", true),
            "import_declaration" => ("Import", true),
            "const_declaration" => ("Const", true),
            _ => ("", false),
        },
        LangStyle::Java => match kind {
            "method_declaration" => ("Method", true),
            "class_declaration" | "record_declaration" => ("Struct", true),
            "interface_declaration" => ("Trait", true),
            "enum_declaration" => ("Enum", true),
            "import_declaration" => ("Import", true),
            "field_declaration" => ("Field", true),
            _ => ("", false),
        },
        LangStyle::CSharp => match kind {
            "method_declaration" => ("Method", true),
            // `record` covers `record class` and `record struct` too.
            "class_declaration" | "record_declaration" | "struct_declaration" => ("Struct", true),
            "interface_declaration" => ("Trait", true),
            "enum_declaration" => ("Enum", true),
            "using_directive" => ("Import", true),
            "field_declaration" | "property_declaration" => ("Field", true),
            _ => ("", false),
        },
        LangStyle::Rust => ("", false), // Handled by extract_rust_item
    };

    if !should_extract {
        return;
    }

    let name = if entity_type == "Import" {
        node_text(node, source).trim().to_string()
    } else if kind == "expression_statement" {
        // Python: extract name from assignment target
        // e.g. "MAX_RETRIES = 3" → "MAX_RETRIES", "name: str" → "name"
        let first_child = node.child(0);
        if let Some(child) = first_child {
            if child.kind() == "assignment" {
                // assignment → left is the target
                child
                    .child_by_field_name("left")
                    .map(|n| node_text(&n, source).to_string())
                    .unwrap_or_default()
            } else if child.kind() == "type" {
                // type annotation: name: str
                let mut cursor = child.walk();
                child
                    .children(&mut cursor)
                    .find(|c| c.kind() == "identifier")
                    .map(|c| node_text(&c, source).to_string())
                    .unwrap_or_default()
            } else {
                String::new()
            }
        } else {
            String::new()
        }
    } else if kind == "lexical_declaration" {
        // TypeScript/JS: const MAX = 3 → extract from variable_declarator
        let mut cursor = node.walk();
        node.children(&mut cursor)
            .find(|c| c.kind() == "variable_declarator")
            .and_then(|vd| vd.child_by_field_name("name"))
            .map(|n| node_text(&n, source).to_string())
            .unwrap_or_default()
    } else if kind == "property_signature"
        || kind == "public_field_definition"
        || kind == "field_definition"
        || kind == "enum_assignment"
    {
        // TS interface/class fields: name might be the first child identifier
        node.child_by_field_name("name")
            .map(|n| node_text(&n, source).to_string())
            .or_else(|| {
                // Fallback: look for property_identifier or identifier
                let mut cursor = node.walk();
                node.children(&mut cursor)
                    .find(|c| c.kind() == "property_identifier" || c.kind() == "identifier")
                    .map(|c| node_text(&c, source).to_string())
            })
            .unwrap_or_default()
    } else if kind == "field_declaration" {
        find_variable_declarator_name(node, source).unwrap_or_default()
    } else {
        node.child_by_field_name("name")
            .map(|n| node_text(&n, source).to_string())
            .unwrap_or_else(|| {
                // Fallback: first identifier child
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if child.kind() == "identifier" || child.kind() == "type_identifier" {
                        return node_text(&child, source).to_string();
                    }
                }
                String::new()
            })
    };

    if name.is_empty() {
        return;
    }

    // Prefix field names with parent type (like Rust Node.confidence)
    let name = match parent_type {
        Some(parent) if entity_type == "Field" && !is_type_literal_member(node) => {
            format!("{}.{}", parent, name)
        }
        _ => name,
    };

    let sig = first_line(node_text(node, source)).trim().to_string();
    let def = if entity_type != "Field" {
        if let Some(t) = parent_type {
            member_definition(t, &name, &sig)
        } else {
            sig
        }
    } else {
        sig
    };

    entities.push(CodeEntity {
        name,
        entity_type: entity_type.into(),
        definition: def,
        file: file.into(),
        line_start: node.start_position().row + 1,
        line_end: node.end_position().row + 1,
    });
}

/// Whether `node` is a property of a TypeScript type literal, such as
/// `size` in `f(o: { size: number })` or `a` in `opts: { a: number }`. It
/// belongs to that anonymous type, not to the class or interface around
/// it, so it keeps its own name.
fn is_type_literal_member(node: &tree_sitter::Node) -> bool {
    node.kind() == "property_signature" && node.parent().is_some_and(|p| p.kind() == "object_type")
}

fn find_variable_declarator_name(node: &tree_sitter::Node, source: &[u8]) -> Option<String> {
    if node.kind() == "variable_declarator" {
        if let Some(name_node) = node.child_by_field_name("name") {
            let name = node_text(&name_node, source).to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
        let mut cursor = node.walk();
        if let Some(identifier) = node
            .children(&mut cursor)
            .find(|child| child.kind() == "identifier")
        {
            let name = node_text(&identifier, source).to_string();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if let Some(name) = find_variable_declarator_name(&child, source) {
            return Some(name);
        }
    }
    None
}

/// Add the instance attributes of a Python class as its fields, named
/// `Class.attribute`: what its `__init__` assigns to `self`, as
/// `self.x = ...` or `self.x: T = ...`, once per name, at the first
/// assignment. A name that the class body defines itself, as a class
/// attribute, an annotation or a method (a property with a setter), is
/// left to that definition.
///
/// Parameters are not fields, not even those of `__init__`: one that
/// `__init__` does not store, such as a value passed on to
/// `super().__init__()`, is no attribute of the instance.
fn extract_python_instance_attributes(
    class: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    entities: &mut Vec<CodeEntity>,
) {
    let class_name = get_name(class, source);
    let Some(body) = class.child_by_field_name("body") else {
        return;
    };
    if class_name.is_empty() {
        return;
    }

    let mut cursor = body.walk();
    let members: Vec<tree_sitter::Node> = body
        .named_children(&mut cursor)
        .map(|member| {
            if member.kind() == "decorated_definition" {
                member.child_by_field_name("definition").unwrap_or(member)
            } else {
                member
            }
        })
        .collect();
    let mut defined: HashSet<&str> = members
        .iter()
        .filter_map(|member| python_class_member_name(member, source))
        .collect();

    for init in &members {
        let is_init = init.kind() == "function_definition"
            && init
                .child_by_field_name("name")
                .is_some_and(|name| node_text(&name, source) == "__init__");
        if !is_init {
            continue;
        }
        let (Some(receiver), Some(init_body)) = (
            python_first_parameter(init, source),
            init.child_by_field_name("body"),
        ) else {
            continue;
        };
        let mut assigned = Vec::new();
        collect_attribute_assignments(&init_body, source, receiver, &mut assigned);
        for (attribute, assignment) in assigned {
            if !defined.insert(attribute) {
                continue;
            }
            entities.push(CodeEntity {
                name: format!("{}.{}", class_name, attribute),
                entity_type: "Field".into(),
                definition: first_line(node_text(&assignment, source))
                    .trim()
                    .to_string(),
                file: file.into(),
                line_start: assignment.start_position().row + 1,
                line_end: assignment.end_position().row + 1,
            });
        }
    }
}

/// The name that a statement directly in a Python class body defines: a
/// method, or a class attribute or annotation (`x = 0`, `x: int`).
fn python_class_member_name<'a>(member: &tree_sitter::Node, source: &'a [u8]) -> Option<&'a str> {
    let name = match member.kind() {
        "function_definition" => member.child_by_field_name("name")?,
        "expression_statement" => member
            .named_child(0)
            .filter(|statement| statement.kind() == "assignment")?
            .child_by_field_name("left")
            .filter(|left| left.kind() == "identifier")?,
        _ => return None,
    };
    Some(node_text(&name, source))
}

/// The name of the first parameter of a Python function: `self` in a method.
fn python_first_parameter<'a>(function: &tree_sitter::Node, source: &'a [u8]) -> Option<&'a str> {
    let parameters = function.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    let first = parameters
        .named_children(&mut cursor)
        .find(|parameter| parameter.kind() != "comment")?;
    let name = match first.kind() {
        "identifier" => first,
        "typed_parameter" => first
            .named_child(0)
            .filter(|name| name.kind() == "identifier")?,
        "default_parameter" | "typed_default_parameter" => first.child_by_field_name("name")?,
        _ => return None,
    };
    Some(node_text(&name, source))
}

/// Each attribute of `receiver` that an assignment under `node` sets
/// (`receiver.x = ...`, also in `a, receiver.x = ...` and
/// `receiver.x = receiver.y = ...`), with the assignment, in source order.
/// Nested functions, lambdas and classes are skipped: there `receiver` may
/// name something else.
fn collect_attribute_assignments<'a, 'tree>(
    node: &tree_sitter::Node<'tree>,
    source: &'a [u8],
    receiver: &str,
    assigned: &mut Vec<(&'a str, tree_sitter::Node<'tree>)>,
) {
    match node.kind() {
        "function_definition" | "lambda" | "class_definition" => return,
        "assignment" => {
            if let Some(left) = node.child_by_field_name("left") {
                let mut targets = Vec::new();
                collect_receiver_attributes(&left, source, receiver, &mut targets);
                assigned.extend(targets.into_iter().map(|attribute| (attribute, *node)));
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        collect_attribute_assignments(&child, source, receiver, assigned);
    }
}

/// The attributes of `receiver` that an assignment target sets: `x` in
/// `receiver.x`, or in a tuple or list of targets.
fn collect_receiver_attributes<'a>(
    target: &tree_sitter::Node,
    source: &'a [u8],
    receiver: &str,
    attributes: &mut Vec<&'a str>,
) {
    match target.kind() {
        "attribute" => {
            let object = target.child_by_field_name("object");
            if object.is_some_and(|o| o.kind() == "identifier" && node_text(&o, source) == receiver)
                && let Some(attribute) = target.child_by_field_name("attribute")
            {
                attributes.push(node_text(&attribute, source));
            }
        }
        "pattern_list" | "tuple_pattern" | "list_pattern" | "list_splat_pattern" => {
            let mut cursor = target.walk();
            for element in target.named_children(&mut cursor) {
                collect_receiver_attributes(&element, source, receiver, attributes);
            }
        }
        _ => {}
    }
}

/// [`CodeReference::receiver_classes`] of `access`, a member access such as
/// `self.x` in Python or `this.x` in Java: the class of `receiver`, if the
/// object of `access` is that receiver. [`add_base_classes`] adds the base
/// classes once the whole file is read.
fn receiver_classes(
    access: &tree_sitter::Node,
    source: &[u8],
    receiver: Option<Receiver>,
) -> Vec<String> {
    // Python `attribute`, JavaScript `member_expression`, Java
    // `field_access` and `method_invocation`, C# `member_access_expression`.
    let object = ["object", "expression"]
        .into_iter()
        .find_map(|field| access.child_by_field_name(field));
    receiver_classes_of(object, source, receiver)
}

/// [`CodeReference::receiver_classes`] of a member access on `object`.
fn receiver_classes_of(
    object: Option<tree_sitter::Node>,
    source: &[u8],
    receiver: Option<Receiver>,
) -> Vec<String> {
    receiver
        .filter(|receiver| object.is_some_and(|object| names_receiver(&object, source, receiver)))
        .map(|receiver| vec![receiver.class.to_string()])
        .unwrap_or_default()
}

/// Whether `object`, the object of a member access, is `receiver`: the
/// parameter or the keyword that names it.
fn names_receiver(object: &tree_sitter::Node, source: &[u8], receiver: &Receiver) -> bool {
    match object.kind() {
        "identifier" => node_text(object, source) == receiver.name,
        "this" => receiver.name == "this",
        _ => false,
    }
}

/// The receiver in the children of `node`, given `outer`, the receiver
/// around it.
fn receiver_within<'a>(
    node: &tree_sitter::Node,
    source: &'a [u8],
    style: LangStyle,
    outer: Option<Receiver<'a>>,
) -> Option<Receiver<'a>> {
    match style {
        LangStyle::Python => python_receiver_within(node, source, outer),
        LangStyle::TypeScript | LangStyle::JavaScript => js_receiver_within(node, source, outer),
        LangStyle::Java => java_receiver_within(node, source, outer),
        LangStyle::CSharp => csharp_receiver_within(node, source, outer),
        LangStyle::Rust | LangStyle::Go => None,
    }
}

/// The receiver in the children of a Python `node`, given `outer`, the
/// receiver around it. A method has its own, unless it is a static method;
/// a function or lambda nested in a method sees the method's, unless it
/// takes a parameter of the same name.
fn python_receiver_within<'a>(
    node: &tree_sitter::Node,
    source: &'a [u8],
    outer: Option<Receiver<'a>>,
) -> Option<Receiver<'a>> {
    match node.kind() {
        "function_definition" => {
            if let Some(class) = python_method_class(node) {
                if python_is_static_method(node, source) {
                    return None;
                }
                return Some(Receiver {
                    name: python_first_parameter(node, source)?,
                    class: node_text(&class.child_by_field_name("name")?, source),
                });
            }
        }
        "lambda" => {}
        _ => return outer,
    }
    outer.filter(|receiver| !python_binds_parameter(node, receiver.name, source))
}

/// The receiver in the children of a TypeScript or JavaScript `node`,
/// given `outer`, the receiver around it. `this` names the class in the
/// body of a class declaration, also in arrow functions there, which keep
/// the `this` around them. A function has a `this` of its own, and so has
/// a method of an object literal: the object. So has a class expression,
/// whose members this module does not record as members of a class.
fn js_receiver_within<'a>(
    node: &tree_sitter::Node,
    source: &'a [u8],
    outer: Option<Receiver<'a>>,
) -> Option<Receiver<'a>> {
    match node.kind() {
        "class_declaration" | "abstract_class_declaration" => this_receiver(node, source),
        "class"
        | "function_declaration"
        | "function_expression"
        | "generator_function_declaration"
        | "generator_function" => None,
        "method_definition"
            if node
                .parent()
                .is_some_and(|parent| parent.kind() != "class_body") =>
        {
            None
        }
        _ => outer,
    }
}

/// The receiver in the children of a Java `node`, given `outer`, the
/// receiver around it. `this` names the class, interface, enum or record
/// whose body it is in, also in lambdas, but not in the body of an
/// anonymous class (`new Runnable() { ... }`, or an enum constant with a
/// body), whose methods this module records as members of the class
/// around it.
fn java_receiver_within<'a>(
    node: &tree_sitter::Node,
    source: &'a [u8],
    outer: Option<Receiver<'a>>,
) -> Option<Receiver<'a>> {
    match node.kind() {
        "class_declaration"
        | "interface_declaration"
        | "enum_declaration"
        | "record_declaration" => this_receiver(node, source),
        "class_body"
            if node.parent().is_some_and(|parent| {
                matches!(
                    parent.kind(),
                    "object_creation_expression" | "enum_constant"
                )
            }) =>
        {
            None
        }
        _ => outer,
    }
}

/// The receiver in the children of a C# `node`, given `outer`, the
/// receiver around it: `this` names the class, struct, record or interface
/// whose body it is in, also in lambdas and local functions.
fn csharp_receiver_within<'a>(
    node: &tree_sitter::Node,
    source: &'a [u8],
    outer: Option<Receiver<'a>>,
) -> Option<Receiver<'a>> {
    match node.kind() {
        "class_declaration"
        | "struct_declaration"
        | "record_declaration"
        | "interface_declaration" => this_receiver(node, source),
        _ => outer,
    }
}

/// The class that a Python function is a method of: the class whose
/// body defines it, possibly under decorators.
fn python_method_class<'tree>(
    function: &tree_sitter::Node<'tree>,
) -> Option<tree_sitter::Node<'tree>> {
    let mut parent = function.parent()?;
    if parent.kind() == "decorated_definition" {
        parent = parent.parent()?;
    }
    let class = parent.parent()?;
    (parent.kind() == "block" && class.kind() == "class_definition").then_some(class)
}

/// Whether a Python method is a `@staticmethod`, which has no receiver.
fn python_is_static_method(method: &tree_sitter::Node, source: &[u8]) -> bool {
    let Some(decorated) = method
        .parent()
        .filter(|parent| parent.kind() == "decorated_definition")
    else {
        return false;
    };
    let mut cursor = decorated.walk();
    decorated
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "decorator")
        .any(|decorator| {
            decorator
                .named_child(0)
                .is_some_and(|expression| node_text(&expression, source) == "staticmethod")
        })
}

/// Whether a Python function or lambda takes a parameter `name`.
fn python_binds_parameter(function: &tree_sitter::Node, name: &str, source: &[u8]) -> bool {
    let Some(parameters) = function.child_by_field_name("parameters") else {
        return false;
    };
    let mut cursor = parameters.walk();
    parameters
        .named_children(&mut cursor)
        .any(|parameter| python_parameter_name(&parameter, source) == Some(name))
}

/// The name that a Python parameter binds: `x` in `x`, `x: int`, `x=0`,
/// `x: int = 0`, `*x` and `**x`.
fn python_parameter_name<'a>(parameter: &tree_sitter::Node, source: &'a [u8]) -> Option<&'a str> {
    match parameter.kind() {
        "identifier" => Some(node_text(parameter, source)),
        "default_parameter" | "typed_default_parameter" => parameter
            .child_by_field_name("name")
            .map(|name| node_text(&name, source)),
        "typed_parameter" | "list_splat_pattern" | "dictionary_splat_pattern" => {
            python_parameter_name(&parameter.named_child(0)?, source)
        }
        _ => None,
    }
}

/// Complete the [`CodeReference::receiver_classes`] of the references
/// that [`receiver_classes`] gave a class with the base classes that the
/// file shows: those the declaration of the class names and, for each
/// base that the file declares too, the bases of that one, and so on.
fn add_base_classes(
    root: &tree_sitter::Node,
    source: &[u8],
    style: LangStyle,
    refs: &mut [CodeReference],
) {
    if refs
        .iter()
        .all(|reference| reference.receiver_classes.is_empty())
    {
        return;
    }
    let bases = class_bases(root, source, style);
    let mut lineages: HashMap<String, Vec<String>> = HashMap::new();
    for reference in refs.iter_mut() {
        let Some(class) = reference.receiver_classes.first().cloned() else {
            continue;
        };
        let lineage = lineages
            .entry(class)
            .or_insert_with_key(|class| class_lineage(class, &bases));
        reference.receiver_classes.clone_from(lineage);
    }
}

/// Each class or similar type that a file declares, at any depth, with
/// the names of its base classes and interfaces in the order its
/// declaration gives them (see [`declared_bases`]). Two classes with the
/// same name share an entry.
fn class_bases<'a>(
    root: &tree_sitter::Node,
    source: &'a [u8],
    style: LangStyle,
) -> HashMap<&'a str, Vec<&'a str>> {
    let mut bases: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if let Some((class, declared)) = declared_bases(&node, source, style) {
            let class_bases = bases.entry(class).or_default();
            for base in declared {
                if !class_bases.contains(&base) {
                    class_bases.push(base);
                }
            }
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return bases;
            }
        }
    }
}

/// The name of the class or similar type that `node` declares, if it is a
/// declaration of one, with the names of the base classes and interfaces
/// that the declaration gives: Python `class C(Base)`, TypeScript and
/// JavaScript `class C extends Base implements I`, Java `class C extends
/// Base implements I` and `interface I extends J`, C# `class C : Base, I`.
fn declared_bases<'a>(
    node: &tree_sitter::Node,
    source: &'a [u8],
    style: LangStyle,
) -> Option<(&'a str, Vec<&'a str>)> {
    let bases: Vec<tree_sitter::Node> = match (style, node.kind()) {
        (LangStyle::Python, "class_definition") => {
            named_children_of(node.child_by_field_name("superclasses"))
        }
        (
            LangStyle::TypeScript | LangStyle::JavaScript,
            "class_declaration" | "abstract_class_declaration",
        ) => {
            // JavaScript names the base right in `class_heritage`;
            // TypeScript in an `extends_clause`, followed by an
            // `implements_clause`.
            let heritage = child_of_kind(node, "class_heritage");
            named_children_of(heritage)
                .into_iter()
                .flat_map(|clause| match clause.kind() {
                    "extends_clause" | "implements_clause" => named_children_of(Some(clause)),
                    _ => vec![clause],
                })
                .collect()
        }
        (
            LangStyle::Java,
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration",
        ) => {
            // `superclass` holds a type; `super_interfaces` (`implements`)
            // and `extends_interfaces` a list of them.
            let mut cursor = node.walk();
            node.named_children(&mut cursor)
                .flat_map(|child| match child.kind() {
                    "superclass" => named_children_of(Some(child)),
                    "super_interfaces" | "extends_interfaces" => {
                        named_children_of(child_of_kind(&child, "type_list"))
                    }
                    _ => Vec::new(),
                })
                .collect()
        }
        (
            LangStyle::CSharp,
            "class_declaration"
            | "struct_declaration"
            | "record_declaration"
            | "interface_declaration",
        ) => named_children_of(child_of_kind(node, "base_list")),
        _ => return None,
    };
    let class = node_text(&node.child_by_field_name("name")?, source);
    let names = bases
        .iter()
        .filter_map(|base| base_name(base, source, style))
        .collect();
    Some((class, names))
}

/// The named children of `node`, if there is one.
fn named_children_of<'tree>(
    node: Option<tree_sitter::Node<'tree>>,
) -> Vec<tree_sitter::Node<'tree>> {
    let Some(node) = node else {
        return Vec::new();
    };
    let mut cursor = node.walk();
    node.named_children(&mut cursor).collect()
}

/// The first child of `node` of `kind`.
fn child_of_kind<'tree>(
    node: &tree_sitter::Node<'tree>,
    kind: &str,
) -> Option<tree_sitter::Node<'tree>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

/// The name of the class that `base`, an entry of the bases a class
/// declaration lists (see [`declared_bases`]), names: `Base` for `Base`,
/// `module.Base` and `Base[T]` in Python, and for `Base`, `pkg.Base` and
/// `Base<T>` in the other languages. None for what names no class, such
/// as Python's `metaclass=Meta` and `*bases`, a JavaScript mixin call
/// (`extends mixin(Base)`) or TypeScript type arguments.
fn base_name<'a>(base: &tree_sitter::Node, source: &'a [u8], style: LangStyle) -> Option<&'a str> {
    match (style, base.kind()) {
        (LangStyle::CSharp, "primary_constructor_base_type") => {
            base_name(&base.child_by_field_name("type")?, source, style)
        }
        (LangStyle::CSharp, _) => csharp_type_name(base).map(|name| node_text(&name, source)),
        (_, "identifier" | "type_identifier") => Some(node_text(base, source)),
        // Python `module.Base`, JavaScript `ns.Base`.
        (_, "attribute" | "member_expression") => ["attribute", "property"]
            .into_iter()
            .find_map(|field| base.child_by_field_name(field))
            .map(|name| node_text(&name, source)),
        // Python `Base[T]`.
        (_, "subscript") => base_name(&base.child_by_field_name("value")?, source, style),
        // TypeScript `Base<T>` and `ns.Base`.
        (_, "generic_type" | "nested_type_identifier")
            if base.child_by_field_name("name").is_some() =>
        {
            base_name(&base.child_by_field_name("name")?, source, style)
        }
        // Java `Base<T>` holds the type first, `pkg.Base` the name last.
        (LangStyle::Java, "generic_type") => base_name(&base.named_child(0)?, source, style),
        (LangStyle::Java, "scoped_type_identifier") => {
            base_name(&last_named_child(base)?, source, style)
        }
        _ => None,
    }
}

/// `class` followed by its base classes in `bases`, theirs, and so on:
/// depth first, from left to right, the order in which Python looks for
/// an attribute in them, and in which Java and TypeScript look in a
/// superclass before an interface. Python's order differs from it only
/// when two bases share a base of their own. A class that comes back is
/// left out, such as `orig.sdist` in `class sdist(orig.sdist)`, which the
/// name cannot tell apart from the class itself.
fn class_lineage(class: &str, bases: &HashMap<&str, Vec<&str>>) -> Vec<String> {
    let mut lineage: Vec<String> = Vec::new();
    let mut pending = vec![class];
    while let Some(next) = pending.pop() {
        if lineage.iter().any(|seen| seen == next) {
            continue;
        }
        lineage.push(next.to_string());
        if let Some(next_bases) = bases.get(next) {
            pending.extend(next_bases.iter().rev());
        }
    }
    lineage
}

/// Extract references for Rust, Python, TypeScript, JavaScript and Go.
/// `receiver` is the one around `node`, if any.
fn extract_ref_universal(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    refs: &mut Vec<CodeReference>,
    style: LangStyle,
    receiver: Option<Receiver>,
) {
    let kind = node.kind();

    // ── FUNCTION/METHOD CALLS ──
    let is_call = match style {
        LangStyle::Rust => kind == "call_expression",
        LangStyle::Python => kind == "call",
        LangStyle::TypeScript | LangStyle::JavaScript => kind == "call_expression",
        LangStyle::Go => kind == "call_expression",
        // Handled by extract_java_refs and extract_csharp_refs.
        LangStyle::Java | LangStyle::CSharp => false,
    };

    if is_call {
        // Get the function being called
        let func_node = match style {
            LangStyle::Python => node.child_by_field_name("function"),
            _ => node.child_by_field_name("function"),
        };

        if let Some(func) = func_node {
            match func.kind() {
                // Simple call: func()
                "identifier" => {
                    let name = node_text(&func, source).to_string();
                    if !is_builtin(&name, style) {
                        refs.push(CodeReference {
                            source_file: file.into(),
                            source_line: node.start_position().row + 1,
                            target_name: name,
                            ref_type: RefType::Calls,
                            receiver_classes: Vec::new(),
                        });
                    }
                }
                // Method call: obj.method() or attribute access call
                "field_expression" | "member_expression" | "attribute" => {
                    if let Some(method) = func
                        .child_by_field_name("field")
                        .or_else(|| func.child_by_field_name("attribute"))
                        .or_else(|| func.child_by_field_name("property"))
                    {
                        refs.push(CodeReference {
                            source_file: file.into(),
                            source_line: node.start_position().row + 1,
                            target_name: node_text(&method, source).to_string(),
                            ref_type: RefType::MethodCall,
                            receiver_classes: receiver_classes(&func, source, receiver),
                        });
                    }
                }
                // Scoped call: Module::func() or Module.func()
                "scoped_identifier" => {
                    let text = node_text(&func, source);
                    if let Some(name) = text.rsplit(&['.', ':'][..]).next()
                        && !name.is_empty()
                    {
                        refs.push(CodeReference {
                            source_file: file.into(),
                            source_line: node.start_position().row + 1,
                            target_name: name.to_string(),
                            ref_type: RefType::Calls,
                            receiver_classes: Vec::new(),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // ── FIELD ACCESS ──
    let is_field_access = match style {
        LangStyle::Rust => kind == "field_expression",
        LangStyle::Python => kind == "attribute",
        LangStyle::TypeScript | LangStyle::JavaScript => kind == "member_expression",
        LangStyle::Go => kind == "selector_expression",
        // Handled by extract_java_refs and extract_csharp_refs.
        LangStyle::Java | LangStyle::CSharp => false,
    };

    if is_field_access {
        // Skip if this is the function part of a call (handled above)
        let is_call_function = node
            .parent()
            .map(|p| {
                let p_kind = p.kind();
                (p_kind == "call_expression" || p_kind == "call")
                    && p.child_by_field_name("function")
                        .map(|f| f.id() == node.id())
                        .unwrap_or(false)
            })
            .unwrap_or(false);

        if !is_call_function {
            let field = match style {
                LangStyle::Rust => node.child_by_field_name("field"),
                LangStyle::Python => node.child_by_field_name("attribute"),
                LangStyle::Go => node.child_by_field_name("field"),
                _ => node.child_by_field_name("property"),
            };

            if let Some(f) = field {
                let name = node_text(&f, source).to_string();
                let is_write = node
                    .parent()
                    .map(|p| {
                        (p.kind() == "assignment_expression"
                            || p.kind() == "assignment"
                            || p.kind() == "augmented_assignment")
                            && p.child_by_field_name("left")
                                .map(|l| l.id() == node.id())
                                .unwrap_or(false)
                    })
                    .unwrap_or(false);

                refs.push(CodeReference {
                    source_file: file.into(),
                    source_line: node.start_position().row + 1,
                    target_name: name,
                    ref_type: if is_write {
                        RefType::WritesField
                    } else {
                        RefType::ReadsField
                    },
                    receiver_classes: receiver_classes(node, source, receiver),
                });
            }
        }
    }

    // ── TYPE REFERENCES (Rust + TS + Go) ──
    if kind == "type_identifier" || kind == "type_annotation" {
        let name = if kind == "type_identifier" {
            node_text(node, source).to_string()
        } else {
            // For type_annotation, find the type_identifier child
            let mut cursor = node.walk();
            node.children(&mut cursor)
                .find(|c| c.kind() == "type_identifier" || c.kind() == "identifier")
                .map(|c| node_text(&c, source).to_string())
                .unwrap_or_default()
        };

        if !name.is_empty() && !is_primitive_type(&name, style) {
            refs.push(CodeReference {
                source_file: file.into(),
                source_line: node.start_position().row + 1,
                target_name: name,
                ref_type: RefType::UsesType,
                receiver_classes: Vec::new(),
            });
        }
    }

    // Python class inheritance: class Child(Base): ...
    if matches!(style, LangStyle::Python)
        && kind == "class_definition"
        && let Some(superclasses) = node.child_by_field_name("superclasses")
    {
        let mut names = std::collections::BTreeSet::new();
        collect_python_superclass_names(&superclasses, source, &mut names);
        for name in names {
            if !is_builtin(&name, style) && !is_primitive_type(&name, style) {
                refs.push(CodeReference {
                    source_file: file.into(),
                    source_line: node.start_position().row + 1,
                    target_name: name,
                    ref_type: RefType::UsesType,
                    receiver_classes: Vec::new(),
                });
            }
        }
    }

    // ── KEYWORD ARGUMENTS (Python: password_hash=value → WritesField) ──
    if kind == "keyword_argument"
        && let Some(name_node) = node.child_by_field_name("name")
    {
        let name = node_text(&name_node, source).to_string();
        if name.len() >= 3 && !is_builtin(&name, style) {
            refs.push(CodeReference {
                source_file: file.into(),
                source_line: node.start_position().row + 1,
                target_name: name,
                ref_type: RefType::WritesField,
                receiver_classes: Vec::new(),
            });
        }
    }

    // ── IMPORTED NAMES as UsesType references ──
    // Python: "from models import User, APIKey" → UsesType for User and APIKey
    // TS/JS: "import { User, Config } from './models'" → UsesType for User and Config
    if kind == "import_from_statement" || kind == "import_statement" {
        // Walk children to find imported identifiers
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            // Python: dotted_name or aliased_import inside import_from_statement
            if child.kind() == "dotted_name" || child.kind() == "aliased_import" {
                // For aliased_import, get the name (not the alias)
                let name = if child.kind() == "aliased_import" {
                    child
                        .child_by_field_name("name")
                        .map(|n| node_text(&n, source).to_string())
                        .unwrap_or_default()
                } else {
                    node_text(&child, source).to_string()
                };
                // Only add if it looks like a type/class name (starts with uppercase)
                // to avoid adding module names as references
                if !name.is_empty()
                    && name
                        .chars()
                        .next()
                        .map(|c| c.is_uppercase())
                        .unwrap_or(false)
                {
                    refs.push(CodeReference {
                        source_file: file.into(),
                        source_line: node.start_position().row + 1,
                        target_name: name,
                        ref_type: RefType::UsesType,
                        receiver_classes: Vec::new(),
                    });
                }
            }
            // TS/JS: import_specifier inside import_clause
            if child.kind() == "import_specifier" {
                let name = child
                    .child_by_field_name("name")
                    .map(|n| node_text(&n, source).to_string())
                    .unwrap_or_else(|| node_text(&child, source).to_string());
                if !name.is_empty() && name.len() >= 2 {
                    refs.push(CodeReference {
                        source_file: file.into(),
                        source_line: node.start_position().row + 1,
                        target_name: name,
                        ref_type: RefType::UsesType,
                        receiver_classes: Vec::new(),
                    });
                }
            }
        }
    }
    // TS/JS export statements: "export { TRPCError } from '...'" or "export * from '...'"
    if kind == "export_specifier" {
        let name = node
            .child_by_field_name("name")
            .map(|n| node_text(&n, source).to_string())
            .unwrap_or_else(|| node_text(node, source).to_string());
        if !name.is_empty() && name.len() >= 2 && !is_builtin(&name, style) {
            refs.push(CodeReference {
                source_file: file.into(),
                source_line: node.start_position().row + 1,
                target_name: name,
                ref_type: RefType::UsesType,
                receiver_classes: Vec::new(),
            });
        }
    }

    // TS/JS named imports in import_clause
    if kind == "import_specifier" {
        let name = node
            .child_by_field_name("name")
            .map(|n| node_text(&n, source).to_string())
            .unwrap_or_else(|| node_text(node, source).to_string());
        if !name.is_empty() && name.len() >= 2 && !is_builtin(&name, style) {
            refs.push(CodeReference {
                source_file: file.into(),
                source_line: node.start_position().row + 1,
                target_name: name,
                ref_type: RefType::UsesType,
                receiver_classes: Vec::new(),
            });
        }
    }
}

/// Extract the references a Java node makes. A `method_invocation` names
/// the method in `name`, after an optional `object`; a `field_access`
/// names the field in `field`; type names are `type_identifier`s.
fn extract_java_refs(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    refs: &mut Vec<CodeReference>,
    receiver: Option<Receiver>,
) {
    match node.kind() {
        // compute(), w.compute(), Widget.create(), this.compute()
        "method_invocation" => {
            if let Some(name) = node.child_by_field_name("name") {
                if node.child_by_field_name("object").is_some() {
                    let classes = receiver_classes(node, source, receiver);
                    let ref_type = RefType::MethodCall;
                    push_reference_through(refs, file, &name, source, ref_type, classes);
                } else if !is_builtin(node_text(&name, source), LangStyle::Java) {
                    let classes = implicit_receiver_classes(receiver);
                    push_reference_through(refs, file, &name, source, RefType::Calls, classes);
                }
            }
        }
        // Owner::getName, this::compute; not the constructor reference
        // Widget::new, which ends with the `new` keyword.
        "method_reference" => {
            if let Some(name) = last_child(node).filter(|n| n.kind() == "identifier") {
                let classes = receiver_classes_of(node.named_child(0), source, receiver);
                let ref_type = RefType::MethodCall;
                push_reference_through(refs, file, &name, source, ref_type, classes);
            }
        }
        // w.size, this.size = size, w.size++
        "field_access" => {
            if let Some(field) = node.child_by_field_name("field") {
                let classes = receiver_classes(node, source, receiver);
                let ref_type = member_access_ref_type(node);
                push_reference_through(refs, file, &field, source, ref_type, classes);
            }
        }
        "type_identifier" if !is_primitive_type(node_text(node, source), LangStyle::Java) => {
            push_reference(refs, file, node, source, RefType::UsesType);
        }
        _ => {}
    }
}

/// The classes that an unqualified Java or C# call, `compute()`, goes
/// through when `receiver` is around it: it calls a method of the class
/// of the receiver, as `this.compute()` would, when the class or one of
/// its base classes has one of that name.
fn implicit_receiver_classes(receiver: Option<Receiver>) -> Vec<String> {
    receiver
        .map(|receiver| vec![receiver.class.to_string()])
        .unwrap_or_default()
}

/// Extract the references a C# node makes. An `invocation_expression`
/// holds the called expression in `function`; a `member_access_expression`
/// (or a `member_binding_expression`, after `?.`) names the member in
/// `name`; type names are plain `identifier`s in a type position.
fn extract_csharp_refs(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    refs: &mut Vec<CodeReference>,
    receiver: Option<Receiver>,
) {
    match node.kind() {
        // Compute(), Build<T>(), w.Compute(), w?.Compute(), this.Compute()
        "invocation_expression" => {
            if let Some(function) = node.child_by_field_name("function")
                && let Some((name, ref_type)) = csharp_callee(&function)
                && (ref_type == RefType::MethodCall
                    || !is_builtin(node_text(&name, source), LangStyle::CSharp))
            {
                let classes = match ref_type {
                    RefType::Calls => implicit_receiver_classes(receiver),
                    _ => receiver_classes(&function, source, receiver),
                };
                push_reference_through(refs, file, &name, source, ref_type, classes);
            }
        }
        // w.Size, x.Size = 3, w?.Size, this.Size; not the method of a call
        "member_access_expression" | "member_binding_expression" if !is_csharp_callee(node) => {
            if let Some(name) = node
                .child_by_field_name("name")
                .and_then(|name| csharp_simple_name(&name))
            {
                let classes = receiver_classes(node, source, receiver);
                let ref_type = member_access_ref_type(node);
                push_reference_through(refs, file, &name, source, ref_type, classes);
            }
        }
        // new Widget { Size = 3 }: an object initializer sets Widget.Size
        "assignment_expression"
            if node
                .parent()
                .is_some_and(|parent| parent.kind() == "initializer_expression") =>
        {
            if let Some(member) = node
                .child_by_field_name("left")
                .filter(|left| left.kind() == "identifier")
            {
                push_reference(refs, file, &member, source, RefType::WritesField);
            }
        }
        // p with { X = 1 } sets X on a copy of p
        "with_initializer" => {
            if let Some(member) = node.named_child(0) {
                push_reference(refs, file, &member, source, RefType::WritesField);
            }
        }
        _ => {}
    }

    for name in csharp_type_names(node) {
        if !is_primitive_type(node_text(&name, source), LangStyle::CSharp) {
            push_reference(refs, file, &name, source, RefType::UsesType);
        }
    }
}

/// The name of the method that an invocation's `function` calls:
/// `Calls` when unqualified (`Compute()`), `MethodCall` on an object
/// (`w.Compute()`, `w?.Compute()`).
fn csharp_callee<'tree>(
    function: &tree_sitter::Node<'tree>,
) -> Option<(tree_sitter::Node<'tree>, RefType)> {
    match function.kind() {
        "identifier" | "generic_name" => {
            csharp_simple_name(function).map(|name| (name, RefType::Calls))
        }
        "member_access_expression" | "member_binding_expression" => function
            .child_by_field_name("name")
            .and_then(|name| csharp_simple_name(&name))
            .map(|name| (name, RefType::MethodCall)),
        // w?.Compute: the member binding after `?.` comes last.
        "conditional_access_expression" => {
            last_child(function).and_then(|binding| csharp_callee(&binding))
        }
        _ => None,
    }
}

/// Whether a C# member access is the method of an invocation (`w.Compute`
/// in `w.Compute()`, `.Compute` in `w?.Compute()`), which is recorded as
/// the call instead.
fn is_csharp_callee(node: &tree_sitter::Node) -> bool {
    let callee = match node.parent() {
        // w?.Compute() invokes the conditional access around the binding.
        Some(parent)
            if node.kind() == "member_binding_expression"
                && parent.kind() == "conditional_access_expression" =>
        {
            parent
        }
        _ => *node,
    };
    callee.parent().is_some_and(|invocation| {
        invocation.kind() == "invocation_expression"
            && invocation
                .child_by_field_name("function")
                .is_some_and(|function| function.id() == callee.id())
    })
}

/// Identifiers naming the types that a C# node holds in a type position:
/// its `type` or `returns` field, the right side of `as` and `is`, and the
/// entries of a base list, type argument list or explicit interface
/// specifier (`void IShape.Draw()`). A type inside another (`Widget[]`,
/// `Widget?`) is found when the walk reaches the outer one, which holds it
/// in its own `type` field.
fn csharp_type_names<'tree>(node: &tree_sitter::Node<'tree>) -> Vec<tree_sitter::Node<'tree>> {
    let types: Vec<tree_sitter::Node> = match node.kind() {
        "base_list" | "type_argument_list" | "explicit_interface_specifier" => {
            let mut cursor = node.walk();
            node.named_children(&mut cursor).collect()
        }
        "as_expression" | "is_expression" => {
            node.child_by_field_name("right").into_iter().collect()
        }
        _ => ["type", "returns"]
            .into_iter()
            .filter_map(|field| node.child_by_field_name(field))
            .collect(),
    };
    types.iter().filter_map(csharp_type_name).collect()
}

/// The identifier that names a type: `Widget` in `Widget`, `List<Widget>`
/// (its type argument list is visited on its own), `Demo.Widget` and
/// `global::Widget`. None for other types, such as `int`, `var` or
/// `Widget[]`.
fn csharp_type_name<'tree>(
    type_node: &tree_sitter::Node<'tree>,
) -> Option<tree_sitter::Node<'tree>> {
    match type_node.kind() {
        "identifier" | "generic_name" => csharp_simple_name(type_node),
        "qualified_name" | "alias_qualified_name" => type_node
            .child_by_field_name("name")
            .and_then(|name| csharp_simple_name(&name)),
        _ => None,
    }
}

/// The identifier of a simple name: `Compute` in `Compute` or `Compute<T>`.
fn csharp_simple_name<'tree>(node: &tree_sitter::Node<'tree>) -> Option<tree_sitter::Node<'tree>> {
    match node.kind() {
        "identifier" => Some(*node),
        "generic_name" => node.named_child(0),
        _ => None,
    }
}

/// Whether a Java or C# member access writes the member (`x.size = 3`,
/// `x.size += 1`, `x.size++`) or only reads it.
fn member_access_ref_type(node: &tree_sitter::Node) -> RefType {
    let written = node.parent().is_some_and(|parent| match parent.kind() {
        "assignment_expression" => parent
            .child_by_field_name("left")
            .is_some_and(|left| left.id() == node.id()),
        // Java ++ and --
        "update_expression" => true,
        // C# ++ and --, not -x.Size or x.Size!
        "prefix_unary_expression" | "postfix_unary_expression" => {
            let mut cursor = parent.walk();
            parent
                .children(&mut cursor)
                .any(|child| matches!(child.kind(), "++" | "--"))
        }
        _ => false,
    });
    if written {
        RefType::WritesField
    } else {
        RefType::ReadsField
    }
}

/// Record a reference to the name that `name_node` spells.
fn push_reference(
    refs: &mut Vec<CodeReference>,
    file: &str,
    name_node: &tree_sitter::Node,
    source: &[u8],
    ref_type: RefType,
) {
    push_reference_through(refs, file, name_node, source, ref_type, Vec::new());
}

/// Record a reference to the name that `name_node` spells, with its
/// [`CodeReference::receiver_classes`].
fn push_reference_through(
    refs: &mut Vec<CodeReference>,
    file: &str,
    name_node: &tree_sitter::Node,
    source: &[u8],
    ref_type: RefType,
    receiver_classes: Vec<String>,
) {
    refs.push(CodeReference {
        source_file: file.into(),
        source_line: name_node.start_position().row + 1,
        target_name: node_text(name_node, source).to_string(),
        ref_type,
        receiver_classes,
    });
}

fn last_child<'tree>(node: &tree_sitter::Node<'tree>) -> Option<tree_sitter::Node<'tree>> {
    node.child_count()
        .checked_sub(1)
        .and_then(|last| node.child(last))
}

fn last_named_child<'tree>(node: &tree_sitter::Node<'tree>) -> Option<tree_sitter::Node<'tree>> {
    node.named_child_count()
        .checked_sub(1)
        .and_then(|last| node.named_child(last))
}

fn collect_python_superclass_names(
    node: &tree_sitter::Node,
    source: &[u8],
    names: &mut std::collections::BTreeSet<String>,
) {
    match node.kind() {
        "attribute" => {
            if let Some(attr) = node.child_by_field_name("attribute") {
                let name = node_text(&attr, source).to_string();
                if looks_like_python_type_name(&name) {
                    names.insert(name);
                }
            }
        }
        "dotted_name" => {
            if let Some(name) = node_text(node, source).rsplit('.').next()
                && looks_like_python_type_name(name)
            {
                names.insert(name.to_string());
            }
        }
        "identifier" => {
            let name = node_text(node, source).to_string();
            if looks_like_python_type_name(&name) {
                names.insert(name);
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_python_superclass_names(&child, source, names);
    }
}

fn looks_like_python_type_name(name: &str) -> bool {
    name.chars()
        .next()
        .map(|c| c.is_uppercase())
        .unwrap_or(false)
}

fn is_builtin(name: &str, style: LangStyle) -> bool {
    match style {
        LangStyle::Rust => [
            "println",
            "eprintln",
            "format",
            "vec",
            "panic",
            "assert",
            "assert_eq",
            "assert_ne",
            "unreachable",
            "todo",
            "unimplemented",
            "dbg",
            "write",
            "writeln",
            "Some",
            "None",
            "Ok",
            "Err",
        ]
        .contains(&name),
        LangStyle::Python => [
            "print",
            "len",
            "range",
            "enumerate",
            "zip",
            "map",
            "filter",
            "str",
            "int",
            "float",
            "bool",
            "list",
            "dict",
            "set",
            "tuple",
            "isinstance",
            "issubclass",
            "type",
            "super",
            "property",
            "staticmethod",
            "classmethod",
            "hasattr",
            "getattr",
            "setattr",
            "open",
            "sorted",
            "reversed",
            "min",
            "max",
            "sum",
            "any",
            "all",
            "abs",
            "round",
            "id",
            "hash",
            "repr",
            "ord",
            "chr",
            "hex",
        ]
        .contains(&name),
        LangStyle::TypeScript | LangStyle::JavaScript => [
            "console",
            "require",
            "setTimeout",
            "setInterval",
            "parseInt",
            "parseFloat",
            "isNaN",
            "Array",
            "Object",
            "Promise",
            "JSON",
            "Math",
            "Date",
            "Error",
            "Map",
            "Set",
            "RegExp",
            "Number",
            "String",
            "Boolean",
            "Symbol",
        ]
        .contains(&name),
        LangStyle::Go => [
            "fmt", "log", "make", "len", "cap", "append", "copy", "delete", "new", "panic",
            "recover", "close", "print", "println",
        ]
        .contains(&name),
        LangStyle::Java | LangStyle::CSharp => [
            "System",
            "String",
            "Integer",
            "Boolean",
            "Double",
            "Float",
            "Object",
            "Class",
            "Math",
            "Arrays",
            "Collections",
            "Console",
            "Convert",
            // C#'s nameof(x) parses as a call.
            "nameof",
        ]
        .contains(&name),
    }
}

fn is_primitive_type(name: &str, style: LangStyle) -> bool {
    match style {
        LangStyle::Rust => RUST_PRIMITIVES.contains(&name),
        LangStyle::Python => [
            "str", "int", "float", "bool", "None", "list", "dict", "set", "tuple", "bytes", "type",
            "object", "Any", "Optional", "List", "Dict", "Set", "Tuple", "Union", "Callable",
        ]
        .contains(&name),
        LangStyle::TypeScript | LangStyle::JavaScript => [
            "string",
            "number",
            "boolean",
            "void",
            "null",
            "undefined",
            "any",
            "never",
            "unknown",
            "object",
            "Array",
            "Promise",
            "Record",
            "Partial",
            "Required",
            "Readonly",
            "Pick",
            "Omit",
        ]
        .contains(&name),
        LangStyle::Go => [
            "int",
            "int8",
            "int16",
            "int32",
            "int64",
            "uint",
            "uint8",
            "uint16",
            "uint32",
            "uint64",
            "float32",
            "float64",
            "string",
            "bool",
            "byte",
            "rune",
            "error",
            "any",
            "comparable",
        ]
        .contains(&name),
        LangStyle::Java | LangStyle::CSharp => [
            "int", "long", "short", "byte", "float", "double", "boolean", "char", "void", "String",
            "Object", "var", "dynamic",
        ]
        .contains(&name),
    }
}

#[derive(Debug, Clone)]
pub struct CodeEntity {
    pub name: String,
    pub entity_type: String, // Function, Struct, Field, Import, Method, Enum, Trait, Const
    pub definition: String,
    pub file: String,
    pub line_start: usize,
    pub line_end: usize,
}

/// The definition text of something that the type `owner` defines, such
/// as a method: `Owner::name — signature`. [`member_owner`] reads it back.
fn member_definition(owner: &str, name: &str, signature: &str) -> String {
    format!("{owner}::{name} — {signature}")
}

/// The type that a field or method is a member of, as this module records
/// it: `Owner` for a field named `Owner.name`, and for a method whose
/// definition is `Owner::name — signature` (see [`member_definition`]).
pub fn member_owner<'a>(name: &'a str, entity_type: &str, definition: &'a str) -> Option<&'a str> {
    match entity_type {
        "Field" => name.rsplit_once('.').map(|(owner, _)| owner),
        "Method" => definition
            .split_once(" — ")?
            .0
            .strip_suffix(name)?
            .strip_suffix("::"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum RefType {
    Calls,
    ReadsField,
    WritesField,
    UsesType,
    MethodCall,
}

impl RefType {
    /// Label of the graph edge recorded for this kind of reference.
    pub fn relation_type(&self) -> &'static str {
        match self {
            RefType::Calls | RefType::MethodCall => "calls",
            RefType::ReadsField => "reads",
            RefType::WritesField => "writes",
            RefType::UsesType => "uses_type",
        }
    }

    /// Inverse of [`RefType::relation_type`]; unknown labels count as calls.
    pub fn from_relation_type(relation: &str) -> Self {
        match relation {
            "reads" => RefType::ReadsField,
            "writes" => RefType::WritesField,
            "uses_type" => RefType::UsesType,
            _ => RefType::Calls,
        }
    }

    /// The kinds of definition ([`CodeEntity::entity_type`]) that a
    /// reference of this kind, in a `language` source file, can name, the
    /// most likely first. A reference links only to a definition of one of
    /// these kinds: a call does not link to a field, nor a type use to a
    /// property that is named after its type.
    ///
    /// Each list follows from the syntax that the extractors in this file
    /// record as this kind of reference in the language.
    pub fn target_kinds(&self, language: LangStyle) -> &'static [&'static str] {
        use LangStyle::*;
        use RefType::*;
        match (language, self) {
            // `f()`, `Type::f()`, and `Pair(a, b)` for a tuple struct.
            (Rust, Calls) => &["Function", "Method", "Struct"],
            // Methods with a default body in a trait are indexed as functions.
            (Rust, MethodCall) => &["Method", "Function"],
            (Rust, ReadsField | WritesField) => &["Field"],
            (Rust, UsesType) => &["Struct", "Enum", "Trait"],

            // Every Go type is indexed as a `Struct`, and `T(x)` converts to
            // one. `pkg.F()` and `pkg.T(x)` are recorded as method calls.
            (Go, Calls) => &["Function", "Struct"],
            (Go, MethodCall) => &["Method", "Function", "Struct"],
            // Method and function values: `h.ServeHTTP`, `pkg.F`.
            (Go, ReadsField) => &["Field", "Const", "Method", "Function"],
            (Go, WritesField) => &["Field"],
            (Go, UsesType) => &["Struct"],

            // Methods and fields are apart: a call names a method. C# can
            // also invoke a delegate stored in a field or property, but that
            // is rare, while library calls named like a project property
            // (`Task.Delay` and a `Delay` property) are common.
            (Java | CSharp, Calls | MethodCall) => &["Method"],
            // A qualifier can name a nested type: `Processor.Arch.BIT_32`.
            (Java, ReadsField) => &["Field", "Enum", "Struct", "Trait"],
            // C# also names methods in `nameof(Type.Method)` and method groups.
            (CSharp, ReadsField) => &["Field", "Enum", "Struct", "Trait", "Method"],
            (Java | CSharp, WritesField) => &["Field"],
            (Java | CSharp, UsesType) => &["Struct", "Trait", "Enum"],

            // An unqualified call names a function, a class (to construct
            // it) or a callable module-level value. Class attributes and
            // methods are reached through an object: `self.save()`.
            (Python, Calls) => &["Function", "Struct", "Const"],
            // `obj.method()`, `module.f()`, `module.Class()`, and callable
            // attributes: `self.handler()`.
            (Python, MethodCall) => &["Method", "Function", "Struct", "Field", "Const"],
            // A property is a method.
            (Python, ReadsField) => &["Field", "Method", "Const", "Struct", "Function"],
            // Attributes, keyword arguments (`User(password_hash=...)`) and
            // properties.
            (Python, WritesField) => &["Field", "Method", "Const"],
            // Imported names (`from fastapi import Depends`) and base classes.
            (Python, UsesType) => &["Struct", "Function", "Const"],

            // `const f = () => ...` is called like a function.
            (TypeScript | JavaScript, Calls) => &["Function", "Const"],
            // Function-typed properties (`opts.onError()`) and members of a
            // namespace import (`ns.f()`). Not constants: the `const`s
            // declared inside functions are indexed too, and member names
            // such as `z.object()` would match them.
            (TypeScript | JavaScript, MethodCall) => &["Method", "Function", "Field"],
            // Getters, and members used as values.
            (TypeScript | JavaScript, ReadsField) => {
                &["Field", "Method", "Function", "Enum", "Struct"]
            }
            // Setters.
            (TypeScript | JavaScript, WritesField) => &["Field", "Method"],
            // Types, and imported or exported names: `import { initTRPC }`.
            (TypeScript | JavaScript, UsesType) => {
                &["Struct", "Trait", "Enum", "Function", "Const"]
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CodeReference {
    pub source_file: String,
    pub source_line: usize,
    pub target_name: String,
    pub ref_type: RefType,
    /// For a reference through the receiver of a method, such as `self.x`
    /// in Python or `this.x` in Java: the class of the receiver, then its
    /// base classes and interfaces as far as the file shows them, in the
    /// order of [`class_lineage`]. Empty for any other reference.
    pub receiver_classes: Vec<String>,
}

/// Parse Rust source and return its definitions only (no references).
pub fn parse_rust_code(source: &str, file_path: &str) -> Vec<CodeEntity> {
    parse_rust_code_with_references(source, file_path).0
}

/// Parse Rust source and return its definitions and its outgoing references.
pub fn parse_rust_code_with_references(
    source: &str,
    file_path: &str,
) -> (Vec<CodeEntity>, Vec<CodeReference>) {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .expect("Error loading Rust grammar");

    let Some(tree) = parser.parse(source, None) else {
        return (Vec::new(), Vec::new());
    };

    let root = tree.root_node();
    let bytes = source.as_bytes();
    let mut entities = Vec::new();
    extract_rust_items(&root, bytes, file_path, &mut entities, None);
    let mut references = Vec::new();
    extract_references(&root, bytes, file_path, &mut references);
    (entities, references)
}

const RUST_PRIMITIVES: &[&str] = &[
    "Self", "str", "bool", "u8", "u16", "u32", "u64", "u128", "i8", "i16", "i32", "i64", "i128",
    "f32", "f64", "usize", "isize", "String", "Vec", "Option", "Result", "HashMap", "HashSet",
    "Box", "Arc", "Rc", "Path", "PathBuf", "Cow", "BTreeMap", "BTreeSet",
];

fn extract_references(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    refs: &mut Vec<CodeReference>,
) {
    match node.kind() {
        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                match func_node.kind() {
                    // Method call: obj.method(args)
                    "field_expression" => {
                        if let Some(method_node) = func_node.child_by_field_name("field") {
                            refs.push(CodeReference {
                                source_file: file.into(),
                                source_line: node.start_position().row + 1,
                                target_name: node_text(&method_node, source).to_string(),
                                ref_type: RefType::MethodCall,
                                receiver_classes: Vec::new(),
                            });
                        }
                    }
                    // Simple function call: func(args)
                    "identifier" => {
                        let name = node_text(&func_node, source).to_string();
                        // Skip common macros and builtins
                        if ![
                            "println",
                            "eprintln",
                            "format",
                            "vec",
                            "panic",
                            "assert",
                            "assert_eq",
                            "assert_ne",
                            "unreachable",
                            "todo",
                            "unimplemented",
                            "dbg",
                            "write",
                            "writeln",
                            "Some",
                            "None",
                            "Ok",
                            "Err",
                        ]
                        .contains(&name.as_str())
                        {
                            refs.push(CodeReference {
                                source_file: file.into(),
                                source_line: node.start_position().row + 1,
                                target_name: name,
                                ref_type: RefType::Calls,
                                receiver_classes: Vec::new(),
                            });
                        }
                    }
                    // Qualified call: Module::func(args)
                    "scoped_identifier" => {
                        // Extract the last segment as the function name
                        let text = node_text(&func_node, source);
                        if let Some(name) = text.rsplit("::").next() {
                            refs.push(CodeReference {
                                source_file: file.into(),
                                source_line: node.start_position().row + 1,
                                target_name: name.to_string(),
                                ref_type: RefType::Calls,
                                receiver_classes: Vec::new(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        "field_expression" => {
            // Skip if parent is a call_expression (handled above as MethodCall)
            let is_method_call = node
                .parent()
                .map(|p| {
                    p.kind() == "call_expression"
                        && p.child_by_field_name("function")
                            .map(|f| f.id() == node.id())
                            .unwrap_or(false)
                })
                .unwrap_or(false);

            if !is_method_call && let Some(field_node) = node.child_by_field_name("field") {
                let field_name = node_text(&field_node, source).to_string();
                // Determine if read or write
                let is_write = node
                    .parent()
                    .map(|p| {
                        p.kind() == "assignment_expression"
                            && p.child_by_field_name("left")
                                .map(|l| l.id() == node.id())
                                .unwrap_or(false)
                    })
                    .unwrap_or(false);
                refs.push(CodeReference {
                    source_file: file.into(),
                    source_line: node.start_position().row + 1,
                    target_name: field_name,
                    ref_type: if is_write {
                        RefType::WritesField
                    } else {
                        RefType::ReadsField
                    },
                    receiver_classes: Vec::new(),
                });
            }
        }
        "type_identifier" => {
            let name = node_text(node, source).to_string();
            if !RUST_PRIMITIVES.contains(&name.as_str()) {
                refs.push(CodeReference {
                    source_file: file.into(),
                    source_line: node.start_position().row + 1,
                    target_name: name,
                    ref_type: RefType::UsesType,
                    receiver_classes: Vec::new(),
                });
            }
        }
        // Python/TS keyword arguments: password_hash=value → WritesField
        "keyword_argument" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(&name_node, source).to_string();
                if name.len() >= 3 {
                    refs.push(CodeReference {
                        source_file: file.into(),
                        source_line: node.start_position().row + 1,
                        target_name: name,
                        ref_type: RefType::WritesField,
                        receiver_classes: Vec::new(),
                    });
                }
            }
        }
        _ => {}
    }

    // Recurse into children
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        extract_references(&child, source, file, refs);
    }
}

fn node_text<'a>(node: &tree_sitter::Node, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// Walk a Rust syntax tree and collect every item definition.
/// Functions inside an `impl` block are recorded as methods of its type.
fn extract_rust_items(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    entities: &mut Vec<CodeEntity>,
    impl_type: Option<&str>,
) {
    if node.kind() == "impl_item" {
        let type_name = node
            .child_by_field_name("type")
            .map(|n| node_text(&n, source).to_string());
        if let Some(body) = node.child_by_field_name("body") {
            let mut cursor = body.walk();
            for child in body.children(&mut cursor) {
                extract_rust_items(&child, source, file, entities, type_name.as_deref());
            }
        }
        return;
    }

    extract_rust_item(node, source, file, entities, impl_type);

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        extract_rust_items(&child, source, file, entities, impl_type);
    }
}

/// Record the definition declared by a single Rust node, if any (no recursion).
fn extract_rust_item(
    node: &tree_sitter::Node,
    source: &[u8],
    file: &str,
    entities: &mut Vec<CodeEntity>,
    impl_type: Option<&str>,
) {
    let line_start = node.start_position().row + 1;
    let line_end = node.end_position().row + 1;
    match node.kind() {
        "function_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(&name_node, source).to_string();
                let signature = first_line(node_text(node, source)).trim();
                let (entity_type, definition) = match impl_type {
                    Some(t) => ("Method", member_definition(t, &name, signature)),
                    None => ("Function", signature.to_string()),
                };
                entities.push(CodeEntity {
                    name,
                    entity_type: entity_type.into(),
                    definition,
                    file: file.into(),
                    line_start,
                    line_end,
                });
            }
        }
        "struct_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let name = node_text(&name_node, source).to_string();
                entities.push(CodeEntity {
                    name: name.clone(),
                    entity_type: "Struct".into(),
                    definition: format!("struct {}", name),
                    file: file.into(),
                    line_start,
                    line_end,
                });
                if let Some(body) = node.child_by_field_name("body") {
                    let mut cursor = body.walk();
                    for child in body.children(&mut cursor) {
                        if child.kind() != "field_declaration" {
                            continue;
                        }
                        if let Some(field_name) = child.child_by_field_name("name") {
                            entities.push(CodeEntity {
                                name: format!("{}.{}", name, node_text(&field_name, source)),
                                entity_type: "Field".into(),
                                definition: node_text(&child, source).trim().to_string(),
                                file: file.into(),
                                line_start: child.start_position().row + 1,
                                line_end: child.end_position().row + 1,
                            });
                        }
                    }
                }
            }
        }
        "enum_item" | "trait_item" | "const_item" | "static_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let entity_type = match node.kind() {
                    "enum_item" => "Enum",
                    "trait_item" => "Trait",
                    _ => "Const",
                };
                entities.push(CodeEntity {
                    name: node_text(&name_node, source).to_string(),
                    entity_type: entity_type.into(),
                    definition: first_line(node_text(node, source)).trim().to_string(),
                    file: file.into(),
                    line_start,
                    line_end,
                });
            }
        }
        "use_declaration" => {
            let text = node_text(node, source).trim().to_string();
            entities.push(CodeEntity {
                name: text.clone(),
                entity_type: "Import".into(),
                definition: text,
                file: file.into(),
                line_start,
                line_end,
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_functions() {
        let code = r#"
pub fn hello(name: &str) -> String {
    format!("Hello, {}", name)
}

fn private_helper() -> bool {
    true
}
"#;
        let entities = parse_rust_code(code, "src/test.rs");
        let fns: Vec<_> = entities
            .iter()
            .filter(|e| e.entity_type == "Function")
            .collect();
        assert_eq!(fns.len(), 2);
        assert!(fns.iter().any(|f| f.name == "hello"));
        assert!(fns.iter().any(|f| f.name == "private_helper"));
    }

    #[test]
    fn test_parse_structs_and_fields() {
        let code = r#"
pub struct Node {
    pub id: u64,
    pub name: String,
    confidence: f32,
}
"#;
        let entities = parse_rust_code(code, "src/model.rs");
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Struct" && e.name == "Node")
        );
        let fields: Vec<_> = entities
            .iter()
            .filter(|e| e.entity_type == "Field")
            .collect();
        assert_eq!(fields.len(), 3);
        assert!(fields.iter().any(|f| f.name == "Node.id"));
        assert!(fields.iter().any(|f| f.name == "Node.name"));
        assert!(fields.iter().any(|f| f.name == "Node.confidence"));
    }

    #[test]
    fn test_parse_use_statements() {
        let code = r#"
use crate::model::Node;
use std::collections::HashMap;
"#;
        let entities = parse_rust_code(code, "src/graph.rs");
        let imports: Vec<_> = entities
            .iter()
            .filter(|e| e.entity_type == "Import")
            .collect();
        assert_eq!(imports.len(), 2);
    }

    #[test]
    fn test_parse_impl_methods() {
        let code = r#"
impl Node {
    pub fn new(id: u64) -> Self {
        Node { id }
    }

    fn helper(&self) -> bool {
        true
    }
}
"#;
        let entities = parse_rust_code(code, "src/model.rs");
        let methods: Vec<_> = entities
            .iter()
            .filter(|e| e.entity_type == "Method")
            .collect();
        assert_eq!(methods.len(), 2);
        assert!(methods.iter().any(|m| m.name == "new"));
        assert!(methods.iter().any(|m| m.name == "helper"));
        // Methods should reference the impl type
        assert!(methods[0].definition.contains("Node::"));
    }

    #[test]
    fn test_parse_enum() {
        let code = r#"
pub enum Source {
    Document,
    Memory,
    Inferred,
}
"#;
        let entities = parse_rust_code(code, "src/model.rs");
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Enum" && e.name == "Source")
        );
    }

    #[test]
    fn test_parse_trait() {
        let code = r#"
pub trait Serializable {
    fn serialize(&self) -> Vec<u8>;
}
"#;
        let entities = parse_rust_code(code, "src/traits.rs");
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Trait" && e.name == "Serializable")
        );
    }

    #[test]
    fn test_parse_const() {
        let code = r#"
pub const MAX_SIZE: usize = 4096;
static COUNTER: AtomicUsize = AtomicUsize::new(0);
"#;
        let entities = parse_rust_code(code, "src/config.rs");
        let consts: Vec<_> = entities
            .iter()
            .filter(|e| e.entity_type == "Const")
            .collect();
        assert_eq!(consts.len(), 2);
    }

    #[test]
    fn test_line_numbers() {
        let code = "fn first() {}\n\nfn second() {}";
        let entities = parse_rust_code(code, "test.rs");
        let first = entities.iter().find(|e| e.name == "first").unwrap();
        let second = entities.iter().find(|e| e.name == "second").unwrap();
        assert_eq!(first.line_start, 1);
        assert_eq!(second.line_start, 3);
    }

    #[test]
    fn test_empty_source() {
        let entities = parse_rust_code("", "empty.rs");
        assert!(entities.is_empty());
    }

    #[test]
    fn test_file_path_preserved() {
        let code = "fn test() {}";
        let entities = parse_rust_code(code, "src/my_module.rs");
        assert_eq!(entities[0].file, "src/my_module.rs");
    }

    #[test]
    fn test_real_world_code() {
        // A more realistic snippet similar to our codebase
        let code = r#"
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeGraph {
    pub nodes: HashMap<u64, Node>,
    pub edges: Vec<Edge>,
}

impl KnowledgeGraph {
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            edges: Vec::new(),
        }
    }

    pub fn add_node(&mut self, node: Node) -> Result<u64, String> {
        Ok(0)
    }
}

pub enum GraphError {
    NotFound(String),
    Invalid(String),
}
"#;
        let entities = parse_rust_code(code, "src/graph.rs");

        // Should find: 2 imports, 1 struct, 2 fields, 2 methods, 1 enum
        assert!(entities.iter().any(|e| e.entity_type == "Import"));
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Struct" && e.name == "KnowledgeGraph")
        );
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Field" && e.name == "KnowledgeGraph.nodes")
        );
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Method" && e.name == "new")
        );
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Method" && e.name == "add_node")
        );
        assert!(
            entities
                .iter()
                .any(|e| e.entity_type == "Enum" && e.name == "GraphError")
        );
    }

    // ── Reference extraction tests ─────────────────────────

    #[test]
    fn test_extract_call_references() {
        let code = r#"
fn caller() {
    let result = chunk_text("hello", 4000, 500);
    let x = other_func();
}
"#;
        let (_, refs) = parse_rust_code_with_references(code, "src/test.rs");
        let calls: Vec<_> = refs
            .iter()
            .filter(|r| r.ref_type == RefType::Calls)
            .collect();
        assert!(
            calls.iter().any(|r| r.target_name == "chunk_text"),
            "Should find chunk_text call"
        );
        assert!(
            calls.iter().any(|r| r.target_name == "other_func"),
            "Should find other_func call"
        );
    }

    #[test]
    fn test_extract_field_read_references() {
        let code = r#"
fn reader(node: Node) {
    let c = node.confidence;
    let t = node.tier;
}
"#;
        let (_, refs) = parse_rust_code_with_references(code, "src/test.rs");
        let reads: Vec<_> = refs
            .iter()
            .filter(|r| r.ref_type == RefType::ReadsField)
            .collect();
        assert!(
            reads.iter().any(|r| r.target_name == "confidence"),
            "Should find confidence read"
        );
        assert!(
            reads.iter().any(|r| r.target_name == "tier"),
            "Should find tier read"
        );
    }

    #[test]
    fn test_extract_field_write_references() {
        let code = r#"
fn writer(node: &mut Node) {
    node.confidence = 0.9;
}
"#;
        let (_, refs) = parse_rust_code_with_references(code, "src/test.rs");
        let writes: Vec<_> = refs
            .iter()
            .filter(|r| r.ref_type == RefType::WritesField)
            .collect();
        assert!(
            writes.iter().any(|r| r.target_name == "confidence"),
            "Should find confidence write"
        );
    }

    #[test]
    fn test_extract_type_references() {
        let code = r#"
fn processor(nodes: Vec<Node>, edges: &[Edge]) -> Option<NodeId> {
    None
}
"#;
        let (_, refs) = parse_rust_code_with_references(code, "src/test.rs");
        let types: Vec<_> = refs
            .iter()
            .filter(|r| r.ref_type == RefType::UsesType)
            .collect();
        assert!(
            types.iter().any(|r| r.target_name == "Node"),
            "Should find Node type usage"
        );
        assert!(
            types.iter().any(|r| r.target_name == "Edge"),
            "Should find Edge type usage"
        );
        assert!(
            types.iter().any(|r| r.target_name == "NodeId"),
            "Should find NodeId type usage"
        );
    }

    #[test]
    fn test_extract_method_call_references() {
        let code = r#"
fn user(kg: &mut KnowledgeGraph) {
    kg.add_node(node);
    let n = kg.lookup("test");
}
"#;
        let (_, refs) = parse_rust_code_with_references(code, "src/test.rs");
        let methods: Vec<_> = refs
            .iter()
            .filter(|r| r.ref_type == RefType::MethodCall)
            .collect();
        assert!(
            methods.iter().any(|r| r.target_name == "add_node"),
            "Should find add_node method call"
        );
        assert!(
            methods.iter().any(|r| r.target_name == "lookup"),
            "Should find lookup method call"
        );
    }

    #[test]
    fn test_v2_returns_both_entities_and_refs() {
        let code = r#"
pub fn hello() -> bool { true }
fn caller() { hello(); }
"#;
        let (entities, refs) = parse_rust_code_with_references(code, "src/test.rs");
        assert!(!entities.is_empty(), "Should return entities");
        assert!(!refs.is_empty(), "Should return references");
        assert!(entities.iter().any(|e| e.name == "hello"));
        assert!(
            refs.iter()
                .any(|r| r.target_name == "hello" && r.ref_type == RefType::Calls)
        );
    }

    #[test]
    fn test_filters_rust_primitives() {
        let code = r#"
fn test(s: String, v: Vec<u64>, h: HashMap<String, bool>) {}
"#;
        let (_, refs) = parse_rust_code_with_references(code, "src/test.rs");
        let types: Vec<_> = refs
            .iter()
            .filter(|r| r.ref_type == RefType::UsesType)
            .collect();
        // String, Vec, HashMap, u64, bool should all be filtered
        assert!(
            types.is_empty(),
            "Primitives should be filtered, got: {:?}",
            types
        );
    }

    #[test]
    fn test_scoped_call() {
        let code = r#"
fn test() {
    let x = Module::function();
}
"#;
        let (_, refs) = parse_rust_code_with_references(code, "src/test.rs");
        assert!(
            refs.iter()
                .any(|r| r.target_name == "function" && r.ref_type == RefType::Calls)
        );
    }

    #[test]
    fn test_reference_line_numbers() {
        let code = "fn a() {}\nfn b() { a(); }";
        let (_, refs) = parse_rust_code_with_references(code, "test.rs");
        let call = refs.iter().find(|r| r.target_name == "a").unwrap();
        assert_eq!(call.source_line, 2);
    }

    #[test]
    fn test_real_codebase_references() {
        let code = std::fs::read_to_string("src/graph.rs").unwrap();
        let (entities, refs) = parse_rust_code_with_references(&code, "src/graph.rs");
        assert!(!entities.is_empty());
        assert!(!refs.is_empty(), "graph.rs should have references");
        // graph.rs uses Node, Edge, etc.
        assert!(
            refs.iter().any(|r| r.ref_type == RefType::UsesType),
            "Should find type usages"
        );
    }

    // ── Multi-language tests via parse_file ──

    #[test]
    fn test_parse_file_rust() {
        let (entities, refs) = parse_file("pub fn hello() {} fn caller() { hello(); }", "test.rs");
        assert!(entities.iter().any(|e| e.name == "hello"));
        assert!(
            refs.iter()
                .any(|r| r.target_name == "hello" && r.ref_type == RefType::Calls)
        );
    }

    #[test]
    fn test_parse_file_python() {
        let code = r#"
class UserService:
    def get_user(self, user_id):
        return self.db.find(user_id)

def process_users():
    service = UserService()
    service.get_user(123)

import os
from pathlib import Path
"#;
        let (entities, refs) = parse_file(code, "app/service.py");
        assert!(
            entities
                .iter()
                .any(|e| e.name == "UserService" && e.entity_type == "Struct"),
            "Should find class: {:?}",
            entities
        );
        assert!(
            entities
                .iter()
                .any(|e| e.name == "process_users" && e.entity_type == "Function"),
            "Should find function: {:?}",
            entities
        );
        assert!(
            entities
                .iter()
                .any(|e| e.name == "get_user" && e.entity_type == "Method"),
            "Should find method: {:?}",
            entities
        );
        assert!(
            entities.iter().any(|e| e.entity_type == "Import"),
            "Should find imports: {:?}",
            entities
        );
        // References
        assert!(
            refs.iter()
                .any(|r| r.target_name == "get_user" && r.ref_type == RefType::MethodCall),
            "Should find method call: {:?}",
            refs
        );
    }

    #[test]
    fn test_parse_file_python_class_inheritance_reference() {
        let code = r#"
class TimeoutException(Exception):
    pass

class ReadTimeout(TimeoutException):
    pass
"#;
        let (_entities, refs) = parse_file(code, "httpx/_exceptions.py");
        assert!(
            refs.iter()
                .any(|r| r.target_name == "TimeoutException" && r.ref_type == RefType::UsesType),
            "Should find class inheritance reference to TimeoutException: {:?}",
            refs
        );
    }

    /// The fields parsed from the Python `code`: name, definition and
    /// first line of each.
    fn python_fields(code: &str) -> Vec<(String, String, usize)> {
        let (entities, _) = parse_file(code, "app/models.py");
        entities
            .into_iter()
            .filter(|e| e.entity_type == "Field")
            .map(|e| (e.name, e.definition, e.line_start))
            .collect()
    }

    fn fields(expected: &[(&str, &str, usize)]) -> Vec<(String, String, usize)> {
        expected
            .iter()
            .map(|&(name, definition, line)| (name.to_string(), definition.to_string(), line))
            .collect()
    }

    #[test]
    fn test_parse_file_python_instance_attributes_are_what_init_assigns() {
        // `admin` is a parameter that `__init__` does not store, and
        // `new_name` a parameter of another method: neither is a field.
        let code = r#"class User:
    def __init__(self, email: str, password_hash: str, admin: bool = False):
        self.email = email
        self.password_hash: str = password_hash
        if admin:
            self.role = "admin"
        else:
            self.role = "member"
        self.email = email.lower()
        self.first, self.last = email.split("@", 1)
        self.created = self.updated = None
        self.tags[0] = None
        self.profile.name = None

    def rename(self, new_name: str = "") -> None:
        self.display_name = new_name
"#;
        assert_eq!(
            python_fields(code),
            fields(&[
                ("User.email", "self.email = email", 3),
                (
                    "User.password_hash",
                    "self.password_hash: str = password_hash",
                    4
                ),
                ("User.role", "self.role = \"admin\"", 6),
                (
                    "User.first",
                    "self.first, self.last = email.split(\"@\", 1)",
                    10
                ),
                (
                    "User.last",
                    "self.first, self.last = email.split(\"@\", 1)",
                    10
                ),
                ("User.created", "self.created = self.updated = None", 11),
                ("User.updated", "self.updated = None", 11),
            ])
        );
    }

    #[test]
    fn test_parse_file_python_class_body_fields_stay() {
        // Annotations and class attributes are fields where the class body
        // declares them. Assigning them in `__init__`, or assigning a
        // property, adds no second node.
        let code = r#"@dataclass
class Point:
    x: int
    y: int = 0

    def moved(self, dx: int) -> "Point":
        return Point(self.x + dx, self.y)


class Settings:
    debug: bool = False
    name = "app"

    def __init__(self, debug: bool, name: str, appname: str):
        self.debug = debug
        self.name = name
        self.appname = appname

    @property
    def appname(self) -> str:
        return self._appname

    @appname.setter
    def appname(self, value: str) -> None:
        self._appname = value
"#;
        assert_eq!(
            python_fields(code),
            fields(&[
                ("Point.x", "x: int", 3),
                ("Point.y", "y: int = 0", 4),
                ("Settings.debug", "debug: bool = False", 11),
                ("Settings.name", "name = \"app\"", 12),
            ])
        );
    }

    #[test]
    fn test_parse_file_python_instance_attributes_of_the_init_receiver_only() {
        // The receiver is the first parameter, whatever its name. Nested
        // functions and classes have their own.
        let code = r#"class Outer:
    def __init__(this, factory):
        this.factory = factory
        self = factory()
        self.size = 0

        class Inner:
            def __init__(self):
                self.value = 1

        def reset(this):
            this.cleared = True

        this.inner = Inner()
"#;
        assert_eq!(
            python_fields(code),
            fields(&[
                ("Outer.factory", "this.factory = factory", 3),
                ("Outer.inner", "this.inner = Inner()", 14),
                ("Inner.value", "self.value = 1", 9),
            ])
        );
    }

    /// The member references parsed from the Python `code`: line, kind,
    /// name and receiver classes of each.
    fn python_member_refs(code: &str) -> Vec<(usize, RefType, String, Vec<String>)> {
        let (_, refs) = parse_file(code, "app/widgets.py");
        refs.into_iter()
            .filter(|r| {
                matches!(
                    r.ref_type,
                    RefType::ReadsField | RefType::WritesField | RefType::MethodCall
                )
            })
            .map(|r| (r.source_line, r.ref_type, r.target_name, r.receiver_classes))
            .collect()
    }

    fn member_refs(
        expected: &[(usize, RefType, &str, &[&str])],
    ) -> Vec<(usize, RefType, String, Vec<String>)> {
        expected
            .iter()
            .map(|(line, ref_type, name, classes)| {
                let classes = classes.iter().map(|class| class.to_string()).collect();
                (*line, ref_type.clone(), name.to_string(), classes)
            })
            .collect()
    }

    #[test]
    fn test_parse_file_python_receiver_references_name_their_class() {
        // Reads, writes and calls through the receiver of a method, `self`
        // or a class method's `cls`, carry the method's class. Other
        // receivers, a static method's parameters and a function's do not.
        let code = r#"class Widget:
    def __init__(self, parent):
        self.parent = parent
        self.size = 0

    def grow(self):
        self.size += 1
        self.parent.resize(self.size)
        return self.render()

    @classmethod
    def create(cls):
        return cls.default_size

    @staticmethod
    def measure(self):
        return self.size


def free(self):
    return self.size
"#;
        let widget: &[&str] = &["Widget"];
        assert_eq!(
            python_member_refs(code),
            member_refs(&[
                (3, RefType::WritesField, "parent", widget),
                (4, RefType::WritesField, "size", widget),
                (7, RefType::WritesField, "size", widget),
                (8, RefType::MethodCall, "resize", &[]),
                (8, RefType::ReadsField, "parent", widget),
                (8, RefType::ReadsField, "size", widget),
                (9, RefType::MethodCall, "render", widget),
                (13, RefType::ReadsField, "default_size", widget),
                (17, RefType::ReadsField, "size", &[]),
                (21, RefType::ReadsField, "size", &[]),
            ])
        );
    }

    #[test]
    fn test_parse_file_python_receiver_of_nested_scopes() {
        // A nested function or lambda sees the method's receiver unless it
        // takes a parameter of the same name. A method of a nested class
        // has a receiver of its own, and so does a decorated method.
        let code = r#"class Outer:
    def run(self):
        def inner():
            return self.a
        shadow = lambda self: self.b
        def rebind(*self):
            return self.c
        class Inner:
            def method(self):
                return self.d
        return [item for item in self.e]

    @property
    def total(self):
        return self.f

    def odd(this, self):
        return this.g, self.h
"#;
        let (outer, inner): (&[&str], &[&str]) = (&["Outer"], &["Inner"]);
        assert_eq!(
            python_member_refs(code),
            member_refs(&[
                (4, RefType::ReadsField, "a", outer),
                (5, RefType::ReadsField, "b", &[]),
                (7, RefType::ReadsField, "c", &[]),
                (10, RefType::ReadsField, "d", inner),
                (11, RefType::ReadsField, "e", outer),
                (15, RefType::ReadsField, "f", outer),
                (18, RefType::ReadsField, "g", outer),
                (18, RefType::ReadsField, "h", &[]),
            ])
        );
    }

    #[test]
    fn test_parse_file_python_receiver_classes_follow_the_bases_in_the_file() {
        // After the class come its bases, depth first and from left to
        // right, through the bases that the file defines too. Keyword
        // arguments are not bases, and a base named like the class itself
        // cannot be told apart from it.
        let code = r#"from lib import External


class Root:
    pass


class Base(Root, metaclass=Meta):
    pass


class Widget(Base, mixins.Mixin, Generic[T], External):
    def show(self):
        return self.visible


class sdist(orig.sdist):
    def run(self):
        return self.files
"#;
        let through_receivers: Vec<_> = python_member_refs(code)
            .into_iter()
            .filter(|(_, _, _, classes)| !classes.is_empty())
            .collect();
        assert_eq!(
            through_receivers,
            member_refs(&[
                (
                    14,
                    RefType::ReadsField,
                    "visible",
                    &["Widget", "Base", "Root", "Mixin", "Generic", "External"]
                ),
                (19, RefType::ReadsField, "files", &["sdist"]),
            ])
        );
    }

    #[test]
    fn test_member_owner_reads_how_members_are_recorded() {
        let code = r#"class User:
    role = "admin"

    def __init__(self, name):
        self.name = name

    def rename(self, name):
        def check(value):
            return value
        self.name = check(name)


def rename(user):
    pass
"#;
        let (entities, _) = parse_file(code, "app/models.py");
        let owners: Vec<(&str, &str, Option<&str>)> = entities
            .iter()
            .filter(|e| e.entity_type != "Import")
            .map(|e| {
                let owner = member_owner(&e.name, &e.entity_type, &e.definition);
                (e.name.as_str(), e.entity_type.as_str(), owner)
            })
            .collect();
        // A function nested in a method is recorded as a method of the
        // class, as `rename` is.
        assert_eq!(
            owners,
            [
                ("User", "Struct", None),
                ("User.name", "Field", Some("User")),
                ("User.role", "Field", Some("User")),
                ("__init__", "Method", Some("User")),
                ("rename", "Method", Some("User")),
                ("check", "Method", Some("User")),
                ("rename", "Function", None),
            ]
        );

        let rust = "impl Node {\n    pub fn new() -> Self { Node }\n}\n";
        let (entities, _) = parse_file(rust, "src/model.rs");
        let new = entities.iter().find(|e| e.name == "new").unwrap();
        assert_eq!(
            member_owner(&new.name, "Method", &new.definition),
            Some("Node")
        );
    }

    /// The references parsed from `code` in `file`, but uses of types:
    /// line, kind, name and receiver classes of each.
    fn member_and_call_refs(code: &str, file: &str) -> Vec<(usize, RefType, String, Vec<String>)> {
        let (_, refs) = parse_file(code, file);
        refs.into_iter()
            .filter(|r| r.ref_type != RefType::UsesType)
            .map(|r| (r.source_line, r.ref_type, r.target_name, r.receiver_classes))
            .collect()
    }

    #[test]
    fn test_parse_file_typescript_this_references_name_their_class() {
        // `this` in a method, also in an arrow function there, is the
        // class. A function and a method of an object literal have a
        // `this` of their own.
        let code = r#"class Widget {
  size = 0;
  grow(): number {
    this.size = this.size + 1;
    const later = () => this.render();
    function detached(this: Panel) {
      return this.size;
    }
    const handlers = {
      click() {
        return this.size;
      },
    };
    return this.render();
  }
  render(): number {
    return this.size;
  }
}

function free(this: Widget) {
  return this.size;
}
"#;
        let widget: &[&str] = &["Widget"];
        assert_eq!(
            member_and_call_refs(code, "src/widget.ts"),
            member_refs(&[
                (4, RefType::WritesField, "size", widget),
                (4, RefType::ReadsField, "size", widget),
                (5, RefType::MethodCall, "render", widget),
                (7, RefType::ReadsField, "size", &[]),
                (11, RefType::ReadsField, "size", &[]),
                (14, RefType::MethodCall, "render", widget),
                (17, RefType::ReadsField, "size", widget),
                (22, RefType::ReadsField, "size", &[]),
            ])
        );
    }

    #[test]
    fn test_parse_file_typescript_this_classes_follow_extends_and_implements() {
        let code = r#"class Shape {
  protected size = 0;
}

class Square extends Shape implements Drawable, ui.Printable {
  draw(): void {
    this.paint(this.size);
  }
}

class Tile extends Mixin<Square> {
  show(): void {
    this.draw();
  }
}
"#;
        let square: &[&str] = &["Square", "Shape", "Drawable", "Printable"];
        assert_eq!(
            member_and_call_refs(code, "src/shapes.ts"),
            member_refs(&[
                (7, RefType::MethodCall, "paint", square),
                (7, RefType::ReadsField, "size", square),
                (13, RefType::MethodCall, "draw", &["Tile", "Mixin"]),
            ])
        );
    }

    /// The members parsed from `code` in `file`: name, kind and owner of
    /// each type, field and method.
    fn members(code: &str, file: &str) -> Vec<(String, String, Option<String>)> {
        let (entities, _) = parse_file(code, file);
        entities
            .iter()
            .filter(|e| {
                matches!(
                    e.entity_type.as_str(),
                    "Struct" | "Trait" | "Field" | "Method"
                )
            })
            .map(|e| {
                let owner = member_owner(&e.name, &e.entity_type, &e.definition);
                (
                    e.name.clone(),
                    e.entity_type.clone(),
                    owner.map(str::to_string),
                )
            })
            .collect()
    }

    fn owned(expected: &[(&str, &str, Option<&str>)]) -> Vec<(String, String, Option<String>)> {
        expected
            .iter()
            .map(|(name, kind, owner)| {
                (
                    name.to_string(),
                    kind.to_string(),
                    owner.map(str::to_string),
                )
            })
            .collect()
    }

    #[test]
    fn test_parse_file_typescript_type_literal_properties_belong_to_no_class() {
        // The properties of a type literal are not fields of the class or
        // interface around it: `this.client` in `Sdk` is not the `client`
        // of its constructor's parameter.
        let code = r#"class Sdk {
  constructor(args?: { client?: Client; key?: string }) {}
}

interface Options {
  retry: { count: number };
}
"#;
        assert_eq!(
            members(code, "src/sdk.ts"),
            owned(&[
                ("Sdk", "Struct", None),
                ("constructor", "Method", Some("Sdk")),
                ("client", "Field", None),
                ("key", "Field", None),
                ("Options", "Trait", None),
                ("Options.retry", "Field", Some("Options")),
                ("count", "Field", None),
            ])
        );
    }

    #[test]
    fn test_parse_file_typescript_abstract_classes_are_classes() {
        let code = r#"abstract class Shape {
  protected size = 0;
  abstract area(): number;
  grow(): void {
    this.size = this.size + 1;
  }
}

class Square extends Shape {
  area(): number {
    return this.size;
  }
}
"#;
        assert_eq!(
            members(code, "src/shapes.ts"),
            owned(&[
                ("Shape", "Struct", None),
                ("Shape.size", "Field", Some("Shape")),
                ("grow", "Method", Some("Shape")),
                ("Square", "Struct", None),
                ("area", "Method", Some("Square")),
            ])
        );
        assert_eq!(
            member_and_call_refs(code, "src/shapes.ts"),
            member_refs(&[
                (5, RefType::WritesField, "size", &["Shape"]),
                (5, RefType::ReadsField, "size", &["Shape"]),
                (11, RefType::ReadsField, "size", &["Square", "Shape"]),
            ])
        );
    }

    #[test]
    fn test_parse_file_javascript_this_references_name_their_class() {
        let code = r#"class Panel extends ui.View {
  open() {
    this.render();
    return function () {
      return this.render();
    };
  }
}
"#;
        assert_eq!(
            member_and_call_refs(code, "src/panel.js"),
            member_refs(&[
                (1, RefType::ReadsField, "View", &[]),
                (3, RefType::MethodCall, "render", &["Panel", "View"]),
                (5, RefType::MethodCall, "render", &[]),
            ])
        );
    }

    #[test]
    fn test_parse_file_java_this_references_name_their_class() {
        // `this` and an unqualified call name the class, also in a lambda,
        // but not in the body of an anonymous class.
        let code = r#"class Widget {
    private int size;

    Widget(int size) {
        this.size = size;
    }

    int grow() {
        this.size++;
        Runnable later = () -> this.render();
        Runnable task = new Runnable() {
            public void run() {
                this.run();
                render();
            }
        };
        Supplier<Integer> supplier = this::render;
        return render() + other.render();
    }

    int render() {
        return size;
    }
}
"#;
        let widget: &[&str] = &["Widget"];
        assert_eq!(
            member_and_call_refs(code, "src/Widget.java"),
            member_refs(&[
                (5, RefType::WritesField, "size", widget),
                (9, RefType::WritesField, "size", widget),
                (10, RefType::MethodCall, "render", widget),
                (13, RefType::MethodCall, "run", &[]),
                (14, RefType::Calls, "render", &[]),
                (17, RefType::MethodCall, "render", widget),
                (18, RefType::Calls, "render", widget),
                (18, RefType::MethodCall, "render", &[]),
            ])
        );
    }

    #[test]
    fn test_parse_file_java_this_classes_follow_superclasses_and_interfaces() {
        let code = r#"class Base extends Root {
}

class Widget extends Base implements Shape, java.io.Serializable, Comparable<Widget> {
    void show() {
        this.paint();
    }
}

interface Shape extends Drawable {
    default void draw() {
        this.paint();
    }
}

enum Kind implements Shape {
    ONE;

    void use() {
        this.draw();
    }
}

record Point(int x) implements Shape {
    int twice() {
        return this.x() * 2;
    }
}
"#;
        assert_eq!(
            member_and_call_refs(code, "src/Widget.java"),
            member_refs(&[
                (
                    6,
                    RefType::MethodCall,
                    "paint",
                    &[
                        "Widget",
                        "Base",
                        "Root",
                        "Shape",
                        "Drawable",
                        "Serializable",
                        "Comparable",
                    ]
                ),
                (12, RefType::MethodCall, "paint", &["Shape", "Drawable"]),
                (
                    20,
                    RefType::MethodCall,
                    "draw",
                    &["Kind", "Shape", "Drawable"]
                ),
                (
                    26,
                    RefType::MethodCall,
                    "x",
                    &["Point", "Shape", "Drawable"]
                ),
            ])
        );
    }

    #[test]
    fn test_parse_file_csharp_this_references_name_their_class() {
        let code = r#"class Widget : Base, IShape
{
    private int size;

    public Widget(int size)
    {
        this.size = size;
    }

    int Grow()
    {
        this.size++;
        Func<int> later = () => this.Render();
        return Render() + other.Render();
    }

    int Render() => size;
}

class Base : Root
{
}

struct Point : IShape
{
    int X;

    int Twice() => this.X * 2;
}

record Item(int Id) : Base(Id)
{
    int Key() => this.Id;
}
"#;
        let widget: &[&str] = &["Widget", "Base", "Root", "IShape"];
        assert_eq!(
            member_and_call_refs(code, "src/Widget.cs"),
            member_refs(&[
                (7, RefType::WritesField, "size", widget),
                (12, RefType::WritesField, "size", widget),
                (13, RefType::MethodCall, "Render", widget),
                (14, RefType::Calls, "Render", widget),
                (14, RefType::MethodCall, "Render", &[]),
                (28, RefType::ReadsField, "X", &["Point", "IShape"]),
                (33, RefType::ReadsField, "Id", &["Item", "Base", "Root"]),
            ])
        );
    }

    #[test]
    fn test_parse_file_typescript() {
        let code = r#"
interface User {
    id: number;
    name: string;
}

class UserRepository {
    findById(id: number): User {
        return this.db.query(id);
    }
}

function processUser(repo: UserRepository): void {
    const user = repo.findById(1);
    console.log(user.name);
}

export const MAX_USERS = 100;
"#;
        let (entities, refs) = parse_file(code, "src/user.ts");
        assert!(
            entities
                .iter()
                .any(|e| e.name == "User" && e.entity_type == "Trait"),
            "Should find interface: {:?}",
            entities
        );
        assert!(
            entities
                .iter()
                .any(|e| e.name == "UserRepository" && e.entity_type == "Struct"),
            "Should find class: {:?}",
            entities
        );
        assert!(
            entities
                .iter()
                .any(|e| e.name == "processUser" && e.entity_type == "Function"),
            "Should find function: {:?}",
            entities
        );
        // References
        assert!(
            refs.iter()
                .any(|r| r.target_name == "findById" && r.ref_type == RefType::MethodCall),
            "Should find method call: {:?}",
            refs
        );
    }

    #[test]
    fn test_parse_file_javascript() {
        let code = r#"
class ApiClient {
    fetch(url) {
        return this.http.get(url);
    }
}

function main() {
    const client = new ApiClient();
    client.fetch("/api/users");
}
"#;
        let (entities, refs) = parse_file(code, "src/api.js");
        assert!(
            entities.iter().any(|e| e.name == "ApiClient"),
            "Should find class: {:?}",
            entities
        );
        assert!(
            refs.iter()
                .any(|r| r.target_name == "fetch" && r.ref_type == RefType::MethodCall),
            "Should find method call: {:?}",
            refs
        );
    }

    #[test]
    fn test_parse_file_go() {
        let code = r#"
package main

import "fmt"

type Server struct {
    Port int
    Host string
}

func NewServer(port int) *Server {
    return &Server{Port: port}
}

func (s *Server) Start() {
    fmt.Println("Starting")
}
"#;
        let (entities, _) = parse_file(code, "main.go");
        assert!(
            entities
                .iter()
                .any(|e| e.name == "NewServer" && e.entity_type == "Function"),
            "Should find function: {:?}",
            entities
        );
        assert!(
            entities.iter().any(|e| e.entity_type == "Method"),
            "Should find method: {:?}",
            entities
        );
        assert!(
            entities
                .iter()
                .any(|e| e.name == "Server" && e.entity_type == "Struct"),
            "Should find struct type declaration: {:?}",
            entities
        );
    }

    #[test]
    fn test_parse_file_go_type_declaration_name() {
        let code = r#"
package chi

type ChainHandler struct {
    Endpoint any
}
"#;
        let (entities, _) = parse_file(code, "chain.go");
        assert!(
            entities
                .iter()
                .any(|e| e.name == "ChainHandler" && e.entity_type == "Struct"),
            "Should find Go type declaration name ChainHandler: {:?}",
            entities
        );
    }

    #[test]
    fn test_parse_file_java() {
        let code = r#"
import java.util.List;

public class UserService {
    private UserRepository repository;

    public User findUser(int id) {
        return repository.findById(id);
    }
}
"#;
        let (entities, _) = parse_file(code, "UserService.java");
        assert!(
            entities
                .iter()
                .any(|e| e.name == "UserService" && e.entity_type == "Struct"),
            "Should find class: {:?}",
            entities
        );
        assert!(
            entities
                .iter()
                .any(|e| e.name == "findUser" && e.entity_type == "Method"),
            "Should find method: {:?}",
            entities
        );
        assert!(
            entities.iter().any(|e| e.entity_type == "Import"),
            "Should find import: {:?}",
            entities
        );
    }

    #[test]
    fn test_parse_file_java_field_and_constructor_type_references() {
        let code = r#"
class PetController {
    private final OwnerRepository owners;

    public PetController(OwnerRepository owners) {
        this.owners = owners;
    }
}
"#;
        let (_entities, refs) = parse_file(code, "PetController.java");
        let owner_refs: Vec<_> = refs
            .iter()
            .filter(|r| r.target_name == "OwnerRepository" && r.ref_type == RefType::UsesType)
            .collect();
        assert!(
            !owner_refs.is_empty(),
            "Should find Java type references to OwnerRepository: {:?}",
            refs
        );
    }

    #[test]
    fn test_parse_file_java_field_entity_uses_variable_name_not_type_name() {
        let code = r#"
class PetController {
    private final OwnerRepository owners;
}
"#;
        let (entities, _) = parse_file(code, "PetController.java");
        assert!(
            entities
                .iter()
                .any(|e| e.name == "PetController.owners" && e.entity_type == "Field"),
            "Should extract Java field entity using variable name: {:?}",
            entities
        );
        assert!(
            !entities
                .iter()
                .any(|e| e.name == "PetController.OwnerRepository" && e.entity_type == "Field"),
            "Should not extract Java field entity using type name: {:?}",
            entities
        );
    }

    /// Target and kind of the references in `refs` of one of `kinds`, in
    /// source order.
    fn refs_of<'a>(refs: &'a [CodeReference], kinds: &[RefType]) -> Vec<(&'a str, RefType)> {
        refs.iter()
            .filter(|r| kinds.contains(&r.ref_type))
            .map(|r| (r.target_name.as_str(), r.ref_type.clone()))
            .collect()
    }

    #[test]
    fn test_parse_file_java_method_calls() {
        let code = r#"
class OwnerService {
    void sync(Owner owner) {
        validate();
        owner.save();
        Owner.create();
        this.repository.findAll().clear();
        owners.stream().map(Owner::getName);
        Supplier<Owner> factory = Owner::new;
    }
}
"#;
        let (_, refs) = parse_file(code, "OwnerService.java");
        assert_eq!(
            refs_of(&refs, &[RefType::Calls, RefType::MethodCall]),
            [
                ("validate", RefType::Calls),
                ("save", RefType::MethodCall),
                ("create", RefType::MethodCall),
                ("clear", RefType::MethodCall),
                ("findAll", RefType::MethodCall),
                ("map", RefType::MethodCall),
                ("stream", RefType::MethodCall),
                ("getName", RefType::MethodCall),
            ]
        );
    }

    #[test]
    fn test_parse_file_java_field_reads_and_writes() {
        let code = r#"
class Counter {
    void update(Widget w) {
        int s = w.size;
        w.size = 3;
        w.total += s;
        w.count++;
        --w.level;
        this.last = -w.delta;
    }
}
"#;
        let (_, refs) = parse_file(code, "Counter.java");
        assert_eq!(
            refs_of(&refs, &[RefType::ReadsField, RefType::WritesField]),
            [
                ("size", RefType::ReadsField),
                ("size", RefType::WritesField),
                ("total", RefType::WritesField),
                ("count", RefType::WritesField),
                ("level", RefType::WritesField),
                ("last", RefType::WritesField),
                ("delta", RefType::ReadsField),
            ]
        );
    }

    #[test]
    fn test_parse_file_csharp_calls() {
        let code = r#"
class OwnerService
{
    void Sync(Owner owner)
    {
        Validate();
        Build<Owner>();
        owner.Save();
        this.Refresh();
        Owner.Create();
        owner?.Notify();
        repository.FindAll().Clear();
        owner.Cast<Pet>();
        Log(nameof(Owner));
    }
}
"#;
        let (_, refs) = parse_file(code, "OwnerService.cs");
        assert_eq!(
            refs_of(&refs, &[RefType::Calls, RefType::MethodCall]),
            [
                ("Validate", RefType::Calls),
                ("Build", RefType::Calls),
                ("Save", RefType::MethodCall),
                ("Refresh", RefType::MethodCall),
                ("Create", RefType::MethodCall),
                ("Notify", RefType::MethodCall),
                ("Clear", RefType::MethodCall),
                ("FindAll", RefType::MethodCall),
                ("Cast", RefType::MethodCall),
                ("Log", RefType::Calls),
            ]
        );
        // A called member is not also a field read.
        assert!(
            refs_of(&refs, &[RefType::ReadsField]).is_empty(),
            "{refs:?}"
        );
    }

    #[test]
    fn test_parse_file_csharp_member_reads_and_writes() {
        let code = r#"
class Counter
{
    void Update(Widget w, Point p)
    {
        var s = w.Size;
        w.Size = 3;
        w.Total += s;
        w.Count++;
        --w.Level;
        this.Last = -w.Delta;
        var name = w?.Name;
        var tag = w.Tag!;
        var made = new Widget { Color = 1 };
        var moved = p with { X = 2 };
    }
}
"#;
        let (_, refs) = parse_file(code, "Counter.cs");
        assert_eq!(
            refs_of(&refs, &[RefType::ReadsField, RefType::WritesField]),
            [
                ("Size", RefType::ReadsField),
                ("Size", RefType::WritesField),
                ("Total", RefType::WritesField),
                ("Count", RefType::WritesField),
                ("Level", RefType::WritesField),
                ("Last", RefType::WritesField),
                ("Delta", RefType::ReadsField),
                ("Name", RefType::ReadsField),
                ("Tag", RefType::ReadsField),
                ("Color", RefType::WritesField),
                ("X", RefType::WritesField),
            ]
        );
    }

    #[test]
    fn test_parse_file_csharp_type_references() {
        let code = r#"
using System.Collections.Generic;

namespace Demo.Shop;

class Cart : Basket, ICheckout
{
    private List<Item> items;
    private Demo.Shop.Coupon coupon;
    public Price Total { get; set; }

    public Receipt Pay(Wallet wallet, Card[] cards, Address? address, String note, int count)
    {
        var order = new Order();
        Discount discount = null;
        var shipping = (Shipping)Find(typeof(Carrier));
        var tax = order as Tax;
        try { } catch (PaymentException e) { }
        return Make<Invoice>();
    }

    void ICheckout.Confirm() { }

    void Load<T>() where T : Stock { }
}
"#;
        let (_, refs) = parse_file(code, "Cart.cs");
        let types: Vec<&str> = refs_of(&refs, &[RefType::UsesType])
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        // Not the namespaces (Demo, Shop), built-in types or `var`.
        assert_eq!(
            types,
            [
                "Basket",
                "ICheckout",
                "List",
                "Item",
                "Coupon",
                "Price",
                "Receipt",
                "Wallet",
                "Card",
                "Address",
                "Order",
                "Discount",
                "Shipping",
                "Carrier",
                "Tax",
                "PaymentException",
                "Invoice",
                "ICheckout",
                "Stock",
            ]
        );
    }

    /// Kind and name of each definition in `entities` other than imports,
    /// in source order.
    fn definitions_of(entities: &[CodeEntity]) -> Vec<(&str, &str)> {
        entities
            .iter()
            .filter(|e| e.entity_type != "Import")
            .map(|e| (e.entity_type.as_str(), e.name.as_str()))
            .collect()
    }

    #[test]
    fn test_parse_file_java_record_and_its_members() {
        let code = r#"
public record Point(int x, int y) implements Shape {
    static final Point ORIGIN = new Point(0, 0);

    double length() {
        return Math.sqrt(x * x + y * y);
    }
}
"#;
        let (entities, _) = parse_file(code, "Point.java");
        assert_eq!(
            definitions_of(&entities),
            [
                ("Struct", "Point"),
                ("Field", "Point.ORIGIN"),
                ("Method", "length"),
            ]
        );
        let length = entities.iter().find(|e| e.name == "length").unwrap();
        assert!(length.definition.starts_with("Point::length"), "{length:?}");
    }

    #[test]
    fn test_parse_file_csharp_structs_and_records_with_their_members() {
        let code = r#"
namespace Demo;

public readonly struct Point
{
    public int X;
    public int Y { get; init; }

    public double Length() => Math.Sqrt(X * X + Y * Y);
}

public record Store
{
    public string Name { get; set; }
}

public record CatalogItem(int Id, string Name);

public record struct Money(decimal Amount);
"#;
        let (entities, _) = parse_file(code, "Shapes.cs");
        assert_eq!(
            definitions_of(&entities),
            [
                ("Struct", "Point"),
                ("Field", "Point.X"),
                ("Field", "Point.Y"),
                ("Method", "Length"),
                ("Struct", "Store"),
                ("Field", "Store.Name"),
                ("Struct", "CatalogItem"),
                ("Struct", "Money"),
            ]
        );
        let length = entities.iter().find(|e| e.name == "Length").unwrap();
        assert!(length.definition.starts_with("Point::Length"), "{length:?}");
    }

    #[test]
    fn test_parse_file_unknown_extension() {
        let (entities, refs) = parse_file("hello world", "readme.txt");
        assert!(entities.is_empty());
        assert!(refs.is_empty());
    }

    #[test]
    fn test_parse_file_detects_language() {
        // Verify all supported extensions are recognized
        assert!(!parse_file("fn x(){}", "test.rs").0.is_empty());
        assert!(!parse_file("def x(): pass", "test.py").0.is_empty());
        assert!(!parse_file("function x(){}", "test.js").0.is_empty());
        assert!(!parse_file("function x(){}", "test.ts").0.is_empty());
        assert!(!parse_file("func x(){}", "test.go").0.is_empty());
    }

    #[test]
    fn test_language_of_follows_the_extension() {
        assert_eq!(language_of("src/main.rs"), Some(LangStyle::Rust));
        assert_eq!(language_of("app/models.py"), Some(LangStyle::Python));
        assert_eq!(language_of("web/App.tsx"), Some(LangStyle::TypeScript));
        assert_eq!(language_of("web/index.jsx"), Some(LangStyle::JavaScript));
        assert_eq!(language_of("chi.go"), Some(LangStyle::Go));
        assert_eq!(language_of("Owner.java"), Some(LangStyle::Java));
        assert_eq!(language_of("Basket.cs"), Some(LangStyle::CSharp));
        assert_eq!(language_of("README.md"), None);
    }

    #[test]
    fn test_target_kinds_are_definition_kinds_a_reference_can_name() {
        use LangStyle::*;
        let definition_kinds = [
            "Function", "Method", "Struct", "Trait", "Enum", "Field", "Const",
        ];
        let ref_types = [
            RefType::Calls,
            RefType::MethodCall,
            RefType::ReadsField,
            RefType::WritesField,
            RefType::UsesType,
        ];
        for language in [Rust, Python, TypeScript, JavaScript, Go, Java, CSharp] {
            for ref_type in &ref_types {
                let kinds = ref_type.target_kinds(language);
                let context = format!("{language:?} {ref_type:?}: {kinds:?}");
                assert!(!kinds.is_empty(), "{context}");
                assert!(
                    kinds.iter().all(|kind| definition_kinds.contains(kind)),
                    "{context}"
                );
                let mut distinct = kinds.to_vec();
                distinct.sort_unstable();
                distinct.dedup();
                assert_eq!(distinct.len(), kinds.len(), "{context}");
            }
            // A plain call never names a field...
            assert!(!RefType::Calls.target_kinds(language).contains(&"Field"));
            // ...a write names a field first...
            assert_eq!(RefType::WritesField.target_kinds(language)[0], "Field");
            // ...and a type use never names a member, such as a property
            // named after its type.
            let type_kinds = RefType::UsesType.target_kinds(language);
            assert!(!type_kinds.contains(&"Field") && !type_kinds.contains(&"Method"));
        }
        // Java and C# keep methods and fields apart: a call names a method.
        for language in [Java, CSharp] {
            assert_eq!(RefType::Calls.target_kinds(language), ["Method"]);
            assert_eq!(RefType::MethodCall.target_kinds(language), ["Method"]);
        }
    }
}
