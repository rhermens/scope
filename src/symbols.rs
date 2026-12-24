use async_lsp::lsp_types::Position;
use tree_sitter::Node;

fn symbol_position(node: Node<'_>, source: &str) -> Position {
    let point = node.start_position();
    let end = node.start_byte();
    let start = end - point.column;
    Position::new(
        point.row as u32,
        source[start..end].encode_utf16().count() as u32,
    )
}

pub(crate) struct DeclaredSymbol {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) scope: String,
    pub(crate) line: usize,
    pub(crate) offset: usize,
    pub(crate) reference_position: Option<Position>,
}

#[derive(Default)]
pub(crate) struct DeclaredSymbols {
    pub(crate) items: Vec<DeclaredSymbol>,
    pub(crate) unresolved_reexports: bool,
}

pub(crate) fn rust(root: Node<'_>, source: &str) -> DeclaredSymbols {
    let mut result = DeclaredSymbols::default();
    let mut cursor = root.walk();
    for item in root.named_children(&mut cursor) {
        let visibility = child(item, "visibility_modifier").map(|node| text(node, source));
        if item.kind() == "use_declaration" {
            if let (Some(scope), Some(clause)) = (visibility, item.child_by_field_name("argument"))
            {
                rust_reexports(clause, source, scope, &mut result);
            }
        } else if let (Some(kind), Some(name)) = (
            rust_item_kind(item.kind()),
            item.child_by_field_name("name"),
        ) {
            result.push_label(
                text(name, source),
                kind,
                visibility.unwrap_or("module and descendants"),
                name,
                visibility.map(|_| name),
                source,
            );
        }
    }
    result
}

pub(crate) fn rust_item_kind(node_kind: &str) -> Option<&str> {
    match node_kind {
        "mod_item" => Some("module"),
        "function_item" | "struct_item" | "enum_item" | "union_item" | "trait_item"
        | "type_item" | "const_item" | "static_item" => node_kind.strip_suffix("_item"),
        _ => None,
    }
}

fn rust_reexports(clause: Node<'_>, source: &str, scope: &str, result: &mut DeclaredSymbols) {
    let mut pending = vec![(clause, None)];
    while let Some((node, prefix)) = pending.pop() {
        match node.kind() {
            "scoped_use_list" => {
                if let Some(list) = node.child_by_field_name("list") {
                    pending.push((
                        list,
                        node.child_by_field_name("path").map(path_name).or(prefix),
                    ));
                }
            }
            "use_list" => pending.extend(named_children_rev(node).map(|child| (child, prefix))),
            "use_wildcard" => result.unresolved_reexports = true,
            "use_as_clause" => {
                if let Some(alias) = node
                    .child_by_field_name("alias")
                    .filter(|alias| text(*alias, source) != "_")
                {
                    result.push(alias, source, "re-export", scope);
                }
            }
            "self" => {
                if let Some(name) = prefix {
                    result.push_label(
                        text(name, source),
                        "re-export",
                        scope,
                        node,
                        Some(node),
                        source,
                    );
                }
            }
            "identifier" | "scoped_identifier" | "type_identifier" => {
                result.push(path_name(node), source, "re-export", scope);
            }
            _ => {}
        }
    }
}

pub(crate) fn ecmascript(root: Node<'_>, source: &str) -> DeclaredSymbols {
    let mut result = DeclaredSymbols::default();
    let mut cursor = root.walk();
    for export in root
        .named_children(&mut cursor)
        .filter(|node| node.kind() == "export_statement")
    {
        if let Some(default) = token(export, "default") {
            let anchor = export
                .child_by_field_name("declaration")
                .and_then(|declaration| declaration.child_by_field_name("name"))
                .unwrap_or(default);
            result.push_label(
                "default",
                "binding",
                "export default",
                default,
                Some(anchor),
                source,
            );
        } else if let Some(declaration) = export.child_by_field_name("declaration") {
            ecmascript_declaration(declaration, source, &mut result);
        } else if let Some(clause) = child(export, "export_clause") {
            ecmascript_export_clause(export, clause, source, &mut result);
        } else if let Some(namespace) = child(export, "namespace_export") {
            let mut cursor = namespace.walk();
            if let Some(name) = namespace
                .children(&mut cursor)
                .find(|node| matches!(node.kind(), "identifier" | "string" | "default"))
            {
                result.push(name, source, "namespace", "re-export");
            }
        } else if token(export, "*").is_some() {
            result.unresolved_reexports = true;
        }
    }
    result
}

fn ecmascript_export_clause(
    export: Node<'_>,
    clause: Node<'_>,
    source: &str,
    result: &mut DeclaredSymbols,
) {
    let reexport = export.child_by_field_name("source").is_some();
    let type_only = token(export, "type").is_some();
    let mut cursor = clause.walk();
    for specifier in clause.named_children(&mut cursor) {
        let Some(name) = specifier
            .child_by_field_name("alias")
            .or_else(|| specifier.child_by_field_name("name"))
        else {
            continue;
        };
        let scope = match (reexport, type_only || token(specifier, "type").is_some()) {
            (false, false) => "export",
            (false, true) => "export type",
            (true, false) => "re-export",
            (true, true) => "type re-export",
        };
        result.push(name, source, "binding", scope);
    }
}

fn ecmascript_declaration(node: Node<'_>, source: &str, result: &mut DeclaredSymbols) {
    if let Some(name) = node.child_by_field_name("name") {
        let scope = if matches!(
            node.kind(),
            "type_alias_declaration" | "interface_declaration"
        ) {
            "export type"
        } else {
            "export"
        };
        let kind = match node.kind() {
            "generator_function_declaration" => "function",
            "type_alias_declaration" => "type alias",
            _ => node
                .kind()
                .strip_suffix("_declaration")
                .unwrap_or("binding"),
        };
        result.push(name, source, kind, scope);
    } else {
        let mut cursor = node.walk();
        for binding in node
            .named_children(&mut cursor)
            .filter(|child| child.kind() == "variable_declarator")
        {
            if let Some(pattern) = binding.child_by_field_name("name") {
                ecmascript_bindings(pattern, source, result);
            }
        }
    }
}

fn ecmascript_bindings(pattern: Node<'_>, source: &str, result: &mut DeclaredSymbols) {
    let mut pending = vec![pattern];
    while let Some(node) = pending.pop() {
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                result.push(node, source, "binding", "export")
            }
            "array_pattern" | "object_pattern" | "rest_pattern" => {
                pending.extend(named_children_rev(node));
            }
            "pair_pattern" | "assignment_pattern" | "object_assignment_pattern" => {
                let field = if node.kind() == "pair_pattern" {
                    "value"
                } else {
                    "left"
                };
                pending.extend(node.child_by_field_name(field));
            }
            _ => {}
        }
    }
}

fn token<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .find(|child| child.kind() == kind)
}

fn path_name(path: Node<'_>) -> Node<'_> {
    path.child_by_field_name("name").unwrap_or(path)
}

fn named_children_rev(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.named_child_count())
        .rev()
        .filter_map(move |index| node.named_child(index as u32))
}

impl DeclaredSymbols {
    fn push(&mut self, name: Node<'_>, source: &str, kind: &str, scope: &str) {
        self.push_label(text(name, source), kind, scope, name, Some(name), source);
    }

    fn push_label(
        &mut self,
        label: &str,
        kind: &str,
        scope: &str,
        at: Node<'_>,
        anchor: Option<Node<'_>>,
        source: &str,
    ) {
        if !label.is_empty() {
            self.items.push(DeclaredSymbol {
                name: label.to_owned(),
                kind: kind.to_owned(),
                scope: scope.to_owned(),
                line: at.start_position().row + 1,
                offset: anchor.unwrap_or(at).start_byte(),
                reference_position: anchor.map(|node| symbol_position(node, source)),
            });
        }
    }
}

fn text<'source>(node: Node<'_>, source: &'source str) -> &'source str {
    source.get(node.byte_range()).unwrap_or_default()
}

fn child<'tree>(node: Node<'tree>, kind: &str) -> Option<Node<'tree>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| child.kind() == kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_position_uses_utf16_columns_after_unicode() {
        let source = "// comment\n/*é🚀*/ export const item = 1;";
        let tree = parse(source, tree_sitter_javascript::LANGUAGE.into());
        let export = child(tree.root_node(), "export_statement").expect("export");
        let declaration = export
            .child_by_field_name("declaration")
            .expect("declaration");
        let declarator = child(declaration, "variable_declarator").expect("declarator");
        let name = declarator.child_by_field_name("name").expect("name");
        assert_eq!(symbol_position(name, source), Position::new(1, 21));
        assert_eq!(
            ecmascript(tree.root_node(), source).items[0].reference_position,
            Some(Position::new(1, 21))
        );
    }

    #[test]
    fn rust_lists_explicit_reexports_but_does_not_guess_glob_names() {
        let source = "pub use crate::items::{Thing as Public, direct, nested::*};";
        let tree = parse(source, tree_sitter_rust::LANGUAGE.into());
        let symbols = rust(tree.root_node(), source);
        assert_eq!(names(&symbols), ["Public", "direct"]);
        assert!(symbols.unresolved_reexports);
    }

    #[test]
    fn ecmascript_lists_module_export_names_but_does_not_guess_glob_names() {
        let source = r#"
            const hidden = 1;
            export const { old: renamed, simple, fallback = 2, ...rest } = source;
            export function visible() {}
            export { hidden as alias };
            export default class Component {}
            export * as group from './group';
            export * from './unknown';
        "#;
        let tree = parse(source, tree_sitter_javascript::LANGUAGE.into());
        let symbols = ecmascript(tree.root_node(), source);
        assert_eq!(
            names(&symbols),
            [
                "renamed", "simple", "fallback", "rest", "visible", "alias", "default", "group"
            ]
        );
        assert!(symbols.unresolved_reexports);
    }

    fn names(symbols: &DeclaredSymbols) -> Vec<&str> {
        symbols
            .items
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect()
    }

    fn parse(source: &str, language: tree_sitter::Language) -> tree_sitter::Tree {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&language).expect("load test grammar");
        let tree = parser.parse(source, None).expect("parse test source");
        assert!(
            !tree.root_node().has_error(),
            "{}",
            tree.root_node().to_sexp()
        );
        tree
    }

    #[test]
    fn rust_lists_module_declarations_with_their_declared_scope() {
        let source = "pub fn open() {}\npub(crate) struct Shared;\nfn local() { let binding = 1; }";
        let tree = parse(source, tree_sitter_rust::LANGUAGE.into());
        let symbols = rust(tree.root_node(), source);
        assert_eq!(
            symbols
                .items
                .iter()
                .map(|symbol| (
                    symbol.name.as_str(),
                    symbol.scope.as_str(),
                    symbol.line,
                    symbol.reference_position.is_some()
                ))
                .collect::<Vec<_>>(),
            [
                ("open", "pub", 1, true),
                ("Shared", "pub(crate)", 2, true),
                ("local", "module and descendants", 3, false)
            ],
        );
    }
}
