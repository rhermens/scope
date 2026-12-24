use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    path::Path,
    rc::Rc,
};

use gpui::{PathBuilder, canvas, point, prelude::*, px, rgb};

use crate::{
    references::{Dependency, ReferenceGroup, ReferenceNode},
    symbols::DeclaredSymbol,
    syntax::ReferenceOwner,
};

use super::{BRANCH_INSET, BranchDirection};

const LOCAL_EDGE_COLOR: u32 = 0x75cdb7;

type ReferenceBranch<'a> = (&'a ReferenceGroup, Vec<&'a ReferenceNode>);
type DependencyBranch<'a> = (&'a ReferenceOwner, Vec<&'a Dependency>);
type SymbolBounds = gpui::Bounds<gpui::Pixels>;
type LocalEdge = (usize, usize);
type EdgeRoute = (LocalEdge, usize);

pub(super) struct LocalGraph<'a> {
    path: Option<&'a Path>,
    symbols: HashMap<usize, usize>,
    edges: BTreeMap<LocalEdge, BranchDirection>,
    bounds: Rc<RefCell<HashMap<usize, SymbolBounds>>>,
}

impl<'a> LocalGraph<'a> {
    pub(super) fn new(path: Option<&'a Path>, symbols: &[DeclaredSymbol]) -> Self {
        Self {
            path,
            symbols: symbols
                .iter()
                .enumerate()
                .map(|(index, symbol)| (symbol.offset, index))
                .collect(),
            edges: BTreeMap::new(),
            bounds: Rc::default(),
        }
    }

    pub(super) fn has_path(&self) -> bool {
        self.path.is_some()
    }

    pub(super) fn has_edges(&self) -> bool {
        !self.edges.is_empty()
    }

    fn target(
        &self,
        path: &Path,
        owner: &ReferenceOwner,
        parent: Option<&ReferenceOwner>,
    ) -> Option<usize> {
        if self.path != Some(path) {
            return None;
        }
        let node = |owner: &ReferenceOwner| match owner {
            ReferenceOwner::Named { offset, .. } => self.symbols.get(offset).copied(),
            _ => None,
        };
        node(owner).or_else(|| parent.and_then(node))
    }

    pub(super) fn reference_branches<'g>(
        &mut self,
        symbol: usize,
        groups: &[&'g ReferenceGroup],
    ) -> Vec<ReferenceBranch<'g>> {
        groups
            .iter()
            .filter_map(|&group| {
                let nodes: Vec<_> = group
                    .nodes
                    .iter()
                    .filter(|node| {
                        let Some(from) = self.target(&group.path, &node.owner, Some(&group.parent))
                        else {
                            return true;
                        };
                        self.edges
                            .entry((from, symbol))
                            .or_insert(BranchDirection::Incoming);
                        false
                    })
                    .collect();
                (!nodes.is_empty()).then_some((group, nodes))
            })
            .collect()
    }

    pub(super) fn dependency_branches<'g>(
        &mut self,
        symbol: usize,
        groups: Vec<DependencyBranch<'g>>,
    ) -> Vec<DependencyBranch<'g>> {
        groups
            .into_iter()
            .filter_map(|(caller, mut dependencies)| {
                dependencies.retain(|dependency| {
                    let Some(to) = self.target(
                        &dependency.path,
                        &dependency.owner,
                        dependency.exported_parent.as_ref(),
                    ) else {
                        return true;
                    };
                    // Both lookups can report the same directed edge.
                    self.edges.insert((symbol, to), BranchDirection::Outgoing);
                    false
                });
                (!dependencies.is_empty()).then_some((caller, dependencies))
            })
            .collect()
    }

    pub(super) fn anchor(&self, index: usize) -> gpui::AnyElement {
        let anchors = self.bounds.clone();
        canvas(
            move |bounds, _, _| {
                anchors.borrow_mut().insert(index, bounds);
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }

    fn routes(&self, direction: BranchDirection) -> (usize, Vec<EdgeRoute>) {
        let mut edges: Vec<_> = self
            .edges
            .iter()
            .filter_map(|(&edge, &side)| (direction == side).then_some(edge))
            .collect();
        edges.sort_unstable_by_key(|&(from, to)| (from.min(to), from.max(to)));
        let mut lane_ends = Vec::new();
        let routes = edges
            .into_iter()
            .map(|(from, to)| {
                let start = from.min(to);
                let end = from.max(to);
                let lane =
                    if let Some(lane) = lane_ends.iter().position(|&previous| previous < start) {
                        lane_ends[lane] = end;
                        lane
                    } else {
                        lane_ends.push(end);
                        lane_ends.len() - 1
                    };
                ((from, to), lane)
            })
            .collect();
        (lane_ends.len(), routes)
    }

    pub(super) fn overlay(self) -> gpui::AnyElement {
        let sides = [BranchDirection::Incoming, BranchDirection::Outgoing]
            .map(|direction| (direction, self.routes(direction)));
        let anchors = self.bounds;
        canvas(
            |_, _, _| {},
            move |_, (), window, _| {
                let anchors = anchors.borrow();
                for (direction, (lanes, routes)) in sides {
                    let incoming = direction == BranchDirection::Incoming;
                    let sign = if incoming { -1. } else { 1. };
                    let anchor_x = |bounds: &SymbolBounds| {
                        if incoming {
                            bounds.origin.x
                        } else {
                            bounds.origin.x + bounds.size.width
                        }
                    };
                    let anchor_y =
                        |bounds: &SymbolBounds| bounds.origin.y + bounds.size.height / 2.;
                    for ((from, to), lane) in routes {
                        let (Some(source), Some(target)) = (anchors.get(&from), anchors.get(&to))
                        else {
                            continue;
                        };
                        let start = point(
                            anchor_x(source),
                            anchor_y(source) + px(if from == to { -6. } else { 6. }),
                        );
                        let end = point(anchor_x(target), anchor_y(target) + px(6.));
                        // Keep local edges between the symbol and the existing branch trunk.
                        let offset =
                            4. + (BRANCH_INSET / 2. - 5.) * (lane + 1) as f32 / (lanes + 1) as f32;
                        let rail = start.x + px(sign * offset);
                        let mut edge = PathBuilder::stroke(px(1.25));
                        edge.move_to(start);
                        edge.line_to(point(rail, start.y));
                        edge.line_to(point(rail, end.y));
                        edge.line_to(end);
                        edge.move_to(point(end.x + px(sign * 4.), end.y - px(3.)));
                        edge.line_to(end);
                        edge.line_to(point(end.x + px(sign * 4.), end.y + px(3.)));
                        if let Ok(path) = edge.build() {
                            window.paint_path(path, rgb(LOCAL_EDGE_COLOR));
                        }
                    }
                }
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use crate::syntax::load_symbols;

    use super::*;

    #[test]
    fn connects_matching_symbols_in_the_open_file_and_keeps_other_branches() -> io::Result<()> {
        let project = tempfile::tempdir()?;
        let path = project.path().join("lib.rs");
        fs::write(&path, "fn caller() { target(); }\npub fn target() {}\n")?;
        let document = load_symbols(&path)?;
        let symbols = &document.symbols.items;
        let owner = |index: usize| ReferenceOwner::Named {
            offset: symbols[index].offset,
            name: symbols[index].name.clone(),
            line: symbols[index].line,
        };
        let open = Path::new("lib.rs");
        let mut graph = LocalGraph::new(Some(open), symbols);
        let reference = ReferenceGroup {
            path: open.into(),
            parent: owner(0),
            nodes: vec![ReferenceNode {
                owner: ReferenceOwner::Unknown,
                sites: Vec::new(),
            }],
        };
        assert!(graph.reference_branches(1, &[&reference]).is_empty());
        assert!(matches!(
            graph.edges.get(&(0, 1)),
            Some(BranchDirection::Incoming)
        ));

        let dependency = |path: &Path, owner| Dependency {
            path: path.into(),
            line: symbols[1].line,
            owner,
            exported_parent: None,
        };
        let local = dependency(open, owner(1));
        let same_name_other_file = dependency(Path::new("other.rs"), owner(1));
        let no_matching_node = dependency(open, ReferenceOwner::Unknown);
        let branches = graph.dependency_branches(
            0,
            vec![(
                &ReferenceOwner::Module,
                vec![&local, &same_name_other_file, &no_matching_node],
            )],
        );
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].1, [&same_name_other_file, &no_matching_node]);
        assert_eq!(graph.edges.len(), 1);
        assert!(matches!(
            graph.edges.get(&(0, 1)),
            Some(BranchDirection::Outgoing)
        ));
        Ok(())
    }

    #[test]
    fn overlapping_edges_use_different_lanes() {
        let mut graph = LocalGraph::new(None, &[]);
        for edge in [(0, 3), (2, 1), (4, 5)] {
            graph.edges.insert(edge, BranchDirection::Outgoing);
        }
        let (lanes, routes) = graph.routes(BranchDirection::Outgoing);
        assert_eq!(lanes, 2);
        assert_eq!(routes, [((0, 3), 0), ((2, 1), 1), ((4, 5), 0)]);
    }
}
