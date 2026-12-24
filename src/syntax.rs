use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
    sync::Arc,
};

use async_lsp::lsp_types::{Position, Range};
use tree_sitter::{Node, Parser, Tree};

use crate::symbols::{self, DeclaredSymbols};

const MAX_PREVIEW_BYTES: usize = 256 * 1024;

pub(crate) struct SymbolDocument {
    pub(crate) language: Language,
    pub(crate) text: Arc<str>,
    pub(crate) symbols: DeclaredSymbols,
}

#[derive(Clone, Copy)]
pub(crate) enum Language {
    Rust,
    JavaScript,
    Jsx,
    TypeScript,
    Tsx,
}

impl Language {
    pub(crate) fn for_path(path: &Path) -> io::Result<Self> {
        let extension = path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);
        match extension.as_deref() {
            Some("rs") => Ok(Self::Rust),
            Some("js" | "mjs" | "cjs") => Ok(Self::JavaScript),
            Some("jsx") => Ok(Self::Jsx),
            Some("ts" | "mts" | "cts") => Ok(Self::TypeScript),
            Some("tsx") => Ok(Self::Tsx),
            _ => Err(io::Error::other(
                "No Tree-sitter grammar configured for this file type.",
            )),
        }
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::JavaScript | Self::Jsx => tree_sitter_javascript::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        }
    }

    fn symbols(self, root: tree_sitter::Node<'_>, source: &str) -> DeclaredSymbols {
        match self {
            Self::Rust => symbols::rust(root, source),
            Self::JavaScript | Self::Jsx | Self::TypeScript | Self::Tsx => {
                symbols::ecmascript(root, source)
            }
        }
    }

    pub(crate) fn lsp_id(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::JavaScript => "javascript",
            Self::Jsx => "javascriptreact",
            Self::TypeScript => "typescript",
            Self::Tsx => "typescriptreact",
        }
    }
}

pub(crate) fn load_symbols(path: &Path) -> io::Result<SymbolDocument> {
    let language = Language::for_path(path)?;
    let source = read_source(path)?;
    Ok(SymbolDocument {
        language,
        symbols: analyze(language, &source)?,
        text: source,
    })
}

fn read_source(path: &Path) -> io::Result<Arc<str>> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("Only regular files can be previewed."));
    }

    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PREVIEW_BYTES {
        return Err(io::Error::other(
            "This file exceeds the 256 KiB preview limit.",
        ));
    }

    let source = std::str::from_utf8(&bytes)
        .ok()
        .filter(|text| !text.contains('\0'))
        .ok_or_else(|| io::Error::other("Only UTF-8 text files can be parsed."))?;
    Ok(Arc::from(source))
}

fn analyze(language: Language, source: &str) -> io::Result<DeclaredSymbols> {
    let tree = parse(language, source)?;
    Ok(language.symbols(tree.root_node(), source))
}

fn parse(language: Language, source: &str) -> io::Result<Tree> {
    let mut parser = Parser::new();
    parser
        .set_language(&language.grammar())
        .map_err(io::Error::other)?;
    parser
        .parse(source, None)
        .ok_or_else(|| io::Error::other("Tree-sitter did not return a syntax tree."))
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum ReferenceOwner {
    Named {
        offset: usize,
        name: String,
        line: usize,
    },
    Module,
    Unknown,
}

pub(crate) struct ReferenceSource {
    tree: Tree,
    source: Arc<str>,
    line_starts: Vec<usize>,
    language: Language,
}

impl ReferenceSource {
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        Self::new(Language::for_path(path)?, read_source(path)?)
    }

    pub(crate) fn new(language: Language, source: Arc<str>) -> io::Result<Self> {
        let tree = parse(language, &source)?;
        let line_starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(offset, _)| offset + 1))
            .collect();
        Ok(Self {
            tree,
            source,
            line_starts,
            language,
        })
    }

    /// Returns the nearest and highest named owners, in that order.
    pub(crate) fn owners_at(&self, line: u32, column: u32) -> (ReferenceOwner, ReferenceOwner) {
        let Some(nodes) = self.owner_nodes_at(line, column) else {
            return (ReferenceOwner::Unknown, ReferenceOwner::Unknown);
        };
        let mut names = nodes.filter_map(|node| self.valid_owner_name(node));
        let nearest = names.next();
        let highest = names.last().or(nearest);
        (self.reference_owner(nearest), self.reference_owner(highest))
    }

    pub(crate) fn dependency_owners_at(
        &self,
        line: u32,
        column: u32,
    ) -> (ReferenceOwner, Option<ReferenceOwner>) {
        let Some(nodes) = self.owner_nodes_at(line, column) else {
            return (ReferenceOwner::Unknown, None);
        };
        let mut nearest = None;
        let mut exported_parent = None;
        for node in nodes {
            let name = self.valid_owner_name(node);
            let exported = match self.language {
                Language::Rust => self.rust_exported_name(node, name),
                _ => self.ecmascript_exported_name(node, name),
            };
            if nearest.is_some() {
                if let Some(exported) = exported {
                    exported_parent = Some(exported);
                }
            } else {
                nearest = name.or(exported);
            }
        }
        (
            self.reference_owner(nearest),
            exported_parent.map(|name| self.reference_owner(Some(name))),
        )
    }

    fn owner_nodes_at(&self, line: u32, column: u32) -> Option<impl Iterator<Item = Node<'_>>> {
        let byte = self.byte_at(line, column)?;
        let first = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(byte, byte + 1);
        Some(std::iter::successors(first, Node::parent))
    }

    fn valid_owner_name<'tree>(&self, node: Node<'tree>) -> Option<Node<'tree>> {
        self.owner_name(node)
            .filter(|name| !name.is_missing() && name.start_byte() < name.end_byte())
    }

    fn rust_exported_name<'tree>(
        &self,
        node: Node<'tree>,
        name: Option<Node<'tree>>,
    ) -> Option<Node<'tree>> {
        let name = name?;
        let is_visible = |item: Node<'tree>| {
            let mut cursor = item.walk();
            item.named_children(&mut cursor)
                .any(|child| child.kind() == "visibility_modifier")
        };
        if node.kind() != "impl_item" {
            return is_visible(node).then_some(name);
        }

        // An impl has no visibility modifier. Use a visible type declared in the same scope.
        let ty = if name.kind() == "generic_type" {
            name.child_by_field_name("type")?
        } else {
            name
        };
        if ty.kind() != "type_identifier" {
            return None;
        }
        let scope = node.parent()?;
        let mut cursor = scope.walk();
        scope.named_children(&mut cursor).find_map(|item| {
            if !matches!(item.kind(), "struct_item" | "enum_item" | "union_item")
                || !is_visible(item)
            {
                return None;
            }
            item.child_by_field_name("name")
                .filter(|name| self.source[name.byte_range()] == self.source[ty.byte_range()])
        })
    }

    fn ecmascript_exported_name<'tree>(
        &self,
        node: Node<'tree>,
        name: Option<Node<'tree>>,
    ) -> Option<Node<'tree>> {
        let declaration = if node.kind() == "variable_declarator" {
            node.parent()?
        } else {
            node
        };
        let scope = declaration.parent()?;
        if scope.kind() == "export_statement"
            && (scope.child_by_field_name("declaration") == Some(declaration)
                || scope.child_by_field_name("value") == Some(declaration))
        {
            return name.or_else(|| {
                let mut cursor = scope.walk();
                scope
                    .children(&mut cursor)
                    .find(|child| child.kind() == "default")
            });
        }

        let name = name?;
        if !matches!(scope.kind(), "program" | "statement_block") {
            return None;
        }
        let mut cursor = scope.walk();
        let exported = scope.named_children(&mut cursor).any(|export| {
            if export.kind() != "export_statement" || export.child_by_field_name("source").is_some()
            {
                return false;
            }
            if export.child_by_field_name("value").is_some_and(|value| {
                value.kind() == "identifier"
                    && self.source[value.byte_range()] == self.source[name.byte_range()]
            }) {
                return true;
            }
            let mut cursor = export.walk();
            let Some(clause) = export
                .named_children(&mut cursor)
                .find(|child| child.kind() == "export_clause")
            else {
                return false;
            };
            let mut cursor = clause.walk();
            clause.named_children(&mut cursor).any(|specifier| {
                specifier.child_by_field_name("name").is_some_and(|local| {
                    self.source[local.byte_range()] == self.source[name.byte_range()]
                })
            })
        });
        exported.then_some(name)
    }

    pub(crate) fn dependency_caller_at(&self, position: Position) -> ReferenceOwner {
        let Some(byte) = self.byte_at(position.line + 1, position.character + 1) else {
            return ReferenceOwner::Unknown;
        };
        let mut node = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(byte, byte + 1);
        let mut fallback = None;
        while let Some(current) = node {
            let name = match current.kind() {
                "export_specifier" | "use_as_clause" => current
                    .child_by_field_name("alias")
                    .or_else(|| current.child_by_field_name("name")),
                "export_statement" => current
                    .children(&mut current.walk())
                    .find(|child| child.kind() == "default"),
                _ => self.owner_name(current),
            };
            if let Some(name) =
                name.filter(|name| !name.is_missing() && name.start_byte() < name.end_byte())
            {
                // A plain local binding does not replace the function that executes its initializer.
                let plain_binding = current.kind() == "variable_declarator"
                    && !current.child_by_field_name("value").is_some_and(|value| {
                        matches!(
                            value.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        )
                    });
                if current.kind() == "export_statement" {
                    return self.reference_owner(fallback.or(Some(name)));
                }
                if !plain_binding {
                    return self.reference_owner(Some(name));
                }
                fallback.get_or_insert(name);
            }
            node = current.parent();
        }
        self.reference_owner(fallback)
    }

    fn reference_owner(&self, name: Option<Node<'_>>) -> ReferenceOwner {
        match name {
            Some(name) => ReferenceOwner::Named {
                offset: name.start_byte(),
                name: self.source[name.byte_range()].into(),
                line: name.start_position().row + 1,
            },
            None => ReferenceOwner::Module,
        }
    }

    pub(crate) fn dependency_scope(&self, anchor: Position) -> Option<(Range, Vec<Position>)> {
        let byte = self.byte_at(anchor.line + 1, anchor.character + 1)?;
        let mut node = self
            .tree
            .root_node()
            .named_descendant_for_byte_range(byte, byte + 1)?;
        loop {
            let is_declaration = self
                .owner_name(node)
                .is_some_and(|name| name.byte_range().contains(&byte));
            let is_export = matches!(
                node.kind(),
                "export_specifier" | "export_statement" | "use_as_clause" | "use_declaration"
            );
            if is_declaration || is_export {
                break;
            }
            node = node.parent()?;
        }
        let position = |byte: usize, row: usize| {
            Position::new(
                row as u32,
                self.source[self.line_starts[row]..byte]
                    .encode_utf16()
                    .count() as u32,
            )
        };
        let scope = Range::new(
            position(node.start_byte(), node.start_position().row),
            position(node.end_byte(), node.end_position().row),
        );
        let mut cursor = node.walk();
        let mut candidates = Vec::new();
        let mut row = node.start_position().row;
        let mut byte = self.line_starts[row];
        let mut character = 0;
        loop {
            let current = cursor.node();
            if matches!(
                current.kind(),
                "identifier"
                    | "type_identifier"
                    | "field_identifier"
                    | "property_identifier"
                    | "private_property_identifier"
                    | "shorthand_property_identifier"
                    | "self"
                    | "this"
            ) && !current.is_missing()
            {
                let next_row = current.start_position().row;
                if next_row != row {
                    row = next_row;
                    byte = self.line_starts[row];
                    character = 0;
                }
                let next_byte = current.start_byte();
                character += self.source[byte..next_byte].encode_utf16().count() as u32;
                byte = next_byte;
                candidates.push(Position::new(row as u32, character));
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return Some((scope, candidates));
                }
            }
        }
    }

    fn byte_at(&self, line: u32, column: u32) -> Option<usize> {
        let row = line.checked_sub(1)? as usize;
        let target = column.checked_sub(1)? as usize;
        let start = *self.line_starts.get(row)?;
        let end = self
            .line_starts
            .get(row + 1)
            .copied()
            .unwrap_or(self.source.len());
        let mut units = 0;
        for (byte, ch) in self.source[start..end]
            .trim_end_matches(['\r', '\n'])
            .char_indices()
        {
            if units == target {
                return Some(start + byte);
            }
            units += ch.len_utf16();
            if units > target {
                break;
            }
        }
        None
    }

    fn owner_name<'tree>(&self, node: Node<'tree>) -> Option<Node<'tree>> {
        if matches!(self.language, Language::Rust) && node.kind() == "impl_item" {
            return node.child_by_field_name("type");
        }
        let named = match self.language {
            Language::Rust => {
                symbols::rust_item_kind(node.kind()).is_some()
                    || matches!(
                        node.kind(),
                        "function_signature_item"
                            | "macro_definition"
                            | "enum_variant"
                            | "field_declaration"
                    )
            }
            _ => matches!(
                node.kind(),
                "function_declaration"
                    | "generator_function_declaration"
                    | "function_expression"
                    | "generator_function"
                    | "method_definition"
                    | "class_declaration"
                    | "class"
                    | "abstract_class_declaration"
                    | "interface_declaration"
                    | "type_alias_declaration"
                    | "enum_declaration"
                    | "internal_module"
                    | "variable_declarator"
                    | "public_field_definition"
                    | "field_definition"
            ),
        };
        named
            .then(|| {
                node.child_by_field_name("name")
                    .or_else(|| node.child_by_field_name("property"))
            })
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_dependencies_to_the_calling_symbol_not_its_local_binding() -> io::Result<()> {
        let prefix = "class View { render() { const result = ";
        let source = ReferenceSource::new(
            Language::TypeScript,
            Arc::from(format!("{prefix}dependency(); }} }}")),
        )?;
        let caller = source.dependency_caller_at(Position::new(0, prefix.len() as u32));
        assert!(matches!(caller, ReferenceOwner::Named { name, .. } if name == "render"));

        let prefix = "function outer() { const inner = () => ";
        let source = ReferenceSource::new(
            Language::TypeScript,
            Arc::from(format!("{prefix}dependency(); }}")),
        )?;
        let caller = source.dependency_caller_at(Position::new(0, prefix.len() as u32));
        assert!(matches!(caller, ReferenceOwner::Named { name, .. } if name == "inner"));
        Ok(())
    }

    #[test]
    fn limits_dependency_candidates_to_the_selected_declaration() -> io::Result<()> {
        let source = ReferenceSource::new(
            Language::TypeScript,
            Arc::from(
                "const other = skip();\nexport const run = () => /*🚀*/ use();\nconst end = skip();\n",
            ),
        )?;
        let (scope, positions) = source
            .dependency_scope(Position::new(1, 13))
            .ok_or_else(|| io::Error::other("Missing declaration scope"))?;
        let use_column = "export const run = () => /*🚀*/ ".encode_utf16().count() as u32;
        assert_eq!(scope.start, Position::new(1, 13));
        assert!(positions.contains(&Position::new(1, use_column)));
        assert!(positions.iter().all(|position| position.line == 1));
        Ok(())
    }

    #[test]
    fn finds_nearest_and_highest_named_owners() -> io::Result<()> {
        let prefix = "namespace App { export class View { render() { return ";
        let source = ReferenceSource::new(
            Language::TypeScript,
            Arc::from(format!("{prefix}answer; }} }} }}")),
        )?;
        let (nearest, highest) = source.owners_at(1, prefix.len() as u32 + 1);
        assert!(matches!(nearest, ReferenceOwner::Named { name, .. } if name == "render"));
        assert!(matches!(highest, ReferenceOwner::Named { name, .. } if name == "App"));
        Ok(())
    }

    #[test]
    fn finds_highest_exported_dependency_parent() -> io::Result<()> {
        for (text, expected) in [
            ("export class Client { constructor() {} }", Some("Client")),
            ("class Client { constructor() {} }", None),
            (
                "class Client { constructor() {} } export { Client as Api };",
                Some("Client"),
            ),
            ("export default class { constructor() {} }", Some("default")),
            (
                "export namespace Api { export class Client { constructor() {} } }",
                Some("Api"),
            ),
        ] {
            let column = text.find("constructor").unwrap() as u32 + 1;
            let source = ReferenceSource::new(Language::TypeScript, Arc::from(text))?;
            let (owner, parent) = source.dependency_owners_at(1, column);
            assert!(matches!(owner, ReferenceOwner::Named { name, .. } if name == "constructor"));
            let parent = match &parent {
                Some(ReferenceOwner::Named { name, .. }) => Some(name.as_str()),
                None => None,
                _ => panic!("Expected a named parent"),
            };
            assert_eq!(parent, expected, "{text}");
        }
        Ok(())
    }

    #[test]
    fn finds_exported_dependency_parent_for_rust_impl() -> io::Result<()> {
        let source = ReferenceSource::new(
            Language::Rust,
            Arc::from("pub struct Client;\nimpl Client { pub fn new() -> Self { Self } }"),
        )?;
        let (owner, parent) = source.dependency_owners_at(2, 22);
        assert!(matches!(owner, ReferenceOwner::Named { name, .. } if name == "new"));
        assert!(
            matches!(parent, Some(ReferenceOwner::Named { name, line: 1, .. }) if name == "Client")
        );
        Ok(())
    }

    #[test]
    fn groups_rust_methods_under_the_impl_type() -> io::Result<()> {
        let prefix = "impl View { fn render(&self) { ";
        let source = ReferenceSource::new(
            Language::Rust,
            Arc::from(format!("{prefix}answer(); }} }}")),
        )?;
        let (nearest, highest) = source.owners_at(1, prefix.len() as u32 + 1);
        assert!(matches!(nearest, ReferenceOwner::Named { name, .. } if name == "render"));
        assert!(matches!(highest, ReferenceOwner::Named { name, .. } if name == "View"));
        Ok(())
    }

    #[test]
    fn locates_the_innermost_named_symbol_at_utf16_positions() -> io::Result<()> {
        let prefix = "    fn inner() { /*🚀*/ ";
        let source = format!("fn outer() {{\n{prefix}answer(); }}\n}}");
        let rust = ReferenceSource::new(Language::Rust, Arc::from(source))?;
        let column = prefix.encode_utf16().count() as u32 + 1;
        assert!(
            matches!(rust.owners_at(2, column).0, ReferenceOwner::Named { name, line: 2, .. } if name == "inner")
        );
        assert_eq!(rust.owners_at(2, column + 100).0, ReferenceOwner::Unknown);

        let prefix = "class Component { render() { return ";
        let source = format!("{prefix}answer; }} }}");
        let ts = ReferenceSource::new(Language::TypeScript, Arc::from(source))?;
        assert!(
            matches!(ts.owners_at(1, prefix.len() as u32 + 1).0, ReferenceOwner::Named { name, .. } if name == "render")
        );

        let js = ReferenceSource::new(Language::JavaScript, Arc::from("answer();"))?;
        assert_eq!(js.owners_at(1, 1).0, ReferenceOwner::Module);
        Ok(())
    }

    #[test]
    fn keeps_declarations_with_syntax_errors_in_their_bodies() -> io::Result<()> {
        let symbols = analyze(Language::Rust, "pub fn main() { let x = ; }")?;
        assert!(symbols.items.iter().any(|symbol| symbol.name == "main"));
        Ok(())
    }

    #[test]
    fn tsx_preview_parses_jsx_and_marks_type_only_exports() -> io::Result<()> {
        let language = Language::for_path(Path::new("component.tsx"))?;
        let symbols = analyze(
            language,
            "export interface Props {}\nexport const View = () => <div />;",
        )?;
        assert_eq!(
            symbols
                .items
                .iter()
                .map(|symbol| (symbol.name.as_str(), symbol.scope.as_str()))
                .collect::<Vec<_>>(),
            [("Props", "export type"), ("View", "export")]
        );
        Ok(())
    }

    #[test]
    fn reports_unsupported_extensions_before_reading_the_file() {
        let result = load_symbols(Path::new("example.txt"));
        assert!(result.is_err_and(|error| error.to_string().contains("Tree-sitter grammar")));
    }
}
