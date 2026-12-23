//! The folder tree on the left of the disk usage view.
//!
//! Folders expand in place. Revealing an entry (clicking it in the treemap)
//! opens every folder above it. When that path is deeper than the panel has
//! room to indent, its middle is collapsed into one `…` line: the first few
//! levels below the top, `…`, the last few levels, then the entry.

use glint_core::SpaceIndex;
use std::collections::HashSet;

/// One line of the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Entry { node: u32, depth: u16 },
    /// The folders from `first` down to `last`, shown as one line. What
    /// follows it, one level deeper, is the contents of `last`.
    Elided { first: u32, last: u32, depth: u16 },
}

#[derive(Default)]
pub struct Tree {
    expanded: HashSet<u32>,
    /// Folders the last reveal opened (rather than the user); the next reveal
    /// closes them again so the tree does not keep growing wider.
    revealed: HashSet<u32>,
    elided: Option<(u32, u32)>,
    /// Built on demand; `None` after any change.
    rows: Option<Vec<Row>>,
}

impl Tree {
    /// A new top folder: drop what revealing did, keep what the user opened.
    pub fn reset_reveal(&mut self) {
        for n in self.revealed.drain() {
            self.expanded.remove(&n);
        }
        self.elided = None;
        self.rows = None;
    }

    pub fn is_expanded(&self, node: u32) -> bool {
        self.expanded.contains(&node)
    }

    /// Open or close a folder.
    pub fn toggle(&mut self, node: u32) {
        if !self.expanded.remove(&node) {
            self.expanded.insert(node);
        }
        self.revealed.remove(&node);
        if self.elided.is_some_and(|(first, _)| first == node) {
            self.elided = None;
        }
        self.rows = None;
    }

    /// Show the folders hidden behind the `…` line.
    pub fn show_elided(&mut self) {
        self.elided = None;
        self.rows = None;
    }

    /// Lay out the lines under `root` (`None`: the volume's top level), if
    /// anything changed since the last time.
    pub fn layout(&mut self, idx: &SpaceIndex, root: Option<u32>) {
        if self.rows.is_none() {
            self.rows = Some(self.build(idx, root));
        }
    }

    /// The lines from the last [`Tree::layout`].
    pub fn rows(&self) -> &[Row] {
        self.rows.as_deref().unwrap_or_default()
    }

    fn build(&self, idx: &SpaceIndex, root: Option<u32>) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut stack: Vec<(u32, u16)> = idx.entries(root).iter().rev().map(|&n| (n, 0)).collect();
        while let Some((node, depth)) = stack.pop() {
            let open = match self.elided {
                Some((first, last)) if first == node => {
                    rows.push(Row::Elided { first, last, depth });
                    Some(last)
                }
                _ => {
                    rows.push(Row::Entry { node, depth });
                    (idx.is_dir(node) && self.expanded.contains(&node)).then_some(node)
                }
            };
            if let Some(dir) = open {
                stack.extend(idx.children(dir).iter().rev().map(|&c| (c, depth + 1)));
            }
        }
        rows
    }

    /// Open the folders above `node` so it has a line of its own, keeping
    /// the deepest line at most `max_depth` levels in.
    pub fn reveal(&mut self, idx: &SpaceIndex, root: Option<u32>, node: u32, max_depth: usize) {
        let Some(chain) = folders_above(idx, root, node) else { return };
        if self.shows(&chain) {
            return;
        }
        for n in self.revealed.drain().collect::<Vec<_>>() {
            if !chain.contains(&n) {
                self.expanded.remove(&n);
            }
        }
        for &d in &chain {
            if self.expanded.insert(d) {
                self.revealed.insert(d);
            }
        }
        self.elided = elision(&chain, max_depth);
        self.rows = None;
    }

    /// Whether an entry under the folders `chain` (top-down) has a line.
    fn shows(&self, chain: &[u32]) -> bool {
        if !chain.iter().all(|d| self.expanded.contains(d)) {
            return false;
        }
        match self.elided {
            // Under the `…` line only the contents of `last` are shown.
            Some((first, last)) if chain.contains(&first) => chain.contains(&last),
            _ => true,
        }
    }

    /// Carry the open folders over to a new snapshot (node ids are only
    /// meaningful within one), matching them up by path.
    pub fn remap(&mut self, old: &SpaceIndex, new: &SpaceIndex) {
        let carry = |set: &HashSet<u32>| -> HashSet<u32> {
            set.iter().filter_map(|&n| new.find_dir(&old.path(n)).flatten()).collect()
        };
        self.expanded = carry(&self.expanded);
        self.revealed = carry(&self.revealed);
        self.elided = None;
        self.rows = None;
    }
}

/// The folders between `root` and `node`, top-down, or `None` if `node` is
/// not under `root`.
fn folders_above(idx: &SpaceIndex, root: Option<u32>, node: u32) -> Option<Vec<u32>> {
    let mut chain = Vec::new();
    let mut cur = idx.parent(node);
    while cur != root {
        let dir = cur?;
        chain.push(dir);
        if chain.len() > 4096 {
            return None;
        }
        cur = idx.parent(dir);
    }
    chain.reverse();
    Some(chain)
}

/// Which stretch of `chain` (the folders above an entry, top-down) to show as
/// `…` so the entry is at most `max_depth` levels in: keep `k` folders at
/// the top and `k` at the bottom, where the `…` line plus those and the entry
/// fit. Hiding a single folder would save nothing, so at least two go.
fn elision(chain: &[u32], max_depth: usize) -> Option<(u32, u32)> {
    let m = chain.len();
    if m <= max_depth {
        return None;
    }
    let k = (max_depth.saturating_sub(1) / 2).max(1);
    (m >= 2 * k + 2).then(|| (chain[k], chain[m - k - 1]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use glint_core::{FileId, FileRecord, FlatEngine, SearchEngine, SizeMetric, VolumeId, VolumeInfo};
    use std::sync::Arc;

    /// `/d1/d2/.../d10/deep.bin`, plus a sibling folder and file at each level.
    fn index() -> Arc<SpaceIndex> {
        let engine = FlatEngine::new();
        let vol = VolumeId::new("V");
        let mut records = Vec::new();
        let mut rec = |id: u64, parent: u64, name: String, dir: bool, size: u64| {
            let mut r = FileRecord::new(FileId::new(id), Some(FileId::new(parent)), vol.clone(), name, String::new(), dir);
            if !dir {
                r.size = Some(size);
                r.allocated = Some(size);
            }
            records.push(r);
        };
        // The volume root (2) is not a record; folder ids start above it.
        let mut parent = 2;
        for level in 1..=10u64 {
            rec(10 + level, parent, format!("d{level}"), true, 0);
            rec(100 + level, parent, format!("side{level}"), true, 0);
            rec(200 + level, 100 + level, format!("small{level}.txt"), false, 1);
            parent = 10 + level;
        }
        rec(99, parent, "deep.bin".into(), false, 1 << 20);
        engine.add_volume_records(&VolumeInfo::new(vol.clone(), "/", "APFS"), records);
        engine.space_index(&vol, SizeMetric::Logical).unwrap()
    }

    fn node(idx: &SpaceIndex, path: &str) -> u32 {
        (0..idx.len()).find(|&n| idx.path(n) == path).unwrap_or_else(|| panic!("no {path}"))
    }

    fn render(tree: &mut Tree, idx: &SpaceIndex) -> Vec<String> {
        tree.layout(idx, None);
        tree.rows()
            .iter()
            .map(|r| match *r {
                Row::Entry { node, depth } => format!("{}{}", "  ".repeat(depth as usize), idx.name(node)),
                Row::Elided { first, last, depth } => {
                    format!("{}… {}..{}", "  ".repeat(depth as usize), idx.name(first), idx.name(last))
                }
            })
            .collect()
    }

    #[test]
    fn folders_expand_and_collapse_in_place() {
        let idx = index();
        let mut tree = Tree::default();
        assert_eq!(render(&mut tree, &idx), ["d1", "side1"]);
        tree.toggle(node(&idx, "/d1"));
        assert_eq!(render(&mut tree, &idx), ["d1", "  d2", "  side2", "side1"]);
        tree.toggle(node(&idx, "/side1"));
        assert_eq!(render(&mut tree, &idx), ["d1", "  d2", "  side2", "side1", "  small1.txt"]);
        tree.toggle(node(&idx, "/d1"));
        assert_eq!(render(&mut tree, &idx), ["d1", "side1", "  small1.txt"]);
    }

    const DEEP: &str = "/d1/d2/d3/d4/d5/d6/d7/d8/d9/d10/deep.bin";

    #[test]
    fn revealing_a_deep_entry_elides_the_middle_of_its_path() {
        let idx = index();
        let mut tree = Tree::default();
        tree.reveal(&idx, None, node(&idx, DEEP), 5);
        assert_eq!(
            render(&mut tree, &idx),
            [
                "d1",
                "  d2",
                "    … d3..d8",
                "      d9",
                "        d10",
                "          deep.bin",
                "        side10",
                "      side9",
                "    side3",
                "  side2",
                "side1",
            ]
        );

        // The hidden folders come back on request.
        tree.show_elided();
        let rows = render(&mut tree, &idx);
        assert!(rows.contains(&format!("{}deep.bin", "  ".repeat(10))), "{rows:?}");
        assert!(rows.iter().any(|r| r == "      d4"));
    }

    #[test]
    fn shallow_entries_and_wide_panels_need_no_elision() {
        let idx = index();
        let mut tree = Tree::default();
        tree.reveal(&idx, None, node(&idx, DEEP), 10);
        assert!(!render(&mut tree, &idx).iter().any(|r| r.contains('…')));

        let mut tree = Tree::default();
        tree.reveal(&idx, None, node(&idx, "/d1/d2/side3/small3.txt"), 2);
        let rows = render(&mut tree, &idx);
        assert!(rows.contains(&"      small3.txt".to_string()), "{rows:?}");
    }

    #[test]
    fn revealing_something_already_shown_changes_nothing() {
        let idx = index();
        let mut tree = Tree::default();
        tree.reveal(&idx, None, node(&idx, DEEP), 5);
        let before = render(&mut tree, &idx);
        // d9 and side9 sit under the `…` line and are visible.
        tree.reveal(&idx, None, node(&idx, "/d1/d2/d3/d4/d5/d6/d7/d8/side9"), 5);
        tree.reveal(&idx, None, node(&idx, "/side1"), 5);
        assert_eq!(render(&mut tree, &idx), before);
    }

    #[test]
    fn a_new_reveal_closes_what_the_last_one_opened_but_not_what_the_user_did() {
        let idx = index();
        let mut tree = Tree::default();
        tree.toggle(node(&idx, "/side1"));
        tree.reveal(&idx, None, node(&idx, DEEP), 5);
        tree.reveal(&idx, None, node(&idx, "/d1/side2/small2.txt"), 5);
        assert_eq!(render(&mut tree, &idx), ["d1", "  d2", "  side2", "    small2.txt", "side1", "  small1.txt"]);
    }

    #[test]
    fn open_folders_survive_a_new_snapshot() {
        let old = index();
        let mut tree = Tree::default();
        tree.toggle(node(&old, "/d1"));
        tree.toggle(node(&old, "/d1/side2"));
        let before = render(&mut tree, &old);
        let new = index();
        tree.remap(&old, &new);
        assert_eq!(render(&mut tree, &new), before);
    }
}
