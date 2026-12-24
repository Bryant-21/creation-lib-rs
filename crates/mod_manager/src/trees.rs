use crate::error::Result;
use crate::op::CancelToken;
use crate::text::{cmp_folded, fold};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataRow {
    pub path: String,
    pub depth: usize,
    /// Index into the paths given to [`DataTree::new`]; `None` for directories.
    pub entry: Option<usize>,
}

fn segment_start(path: &str, depth: usize) -> usize {
    match depth {
        0 => 0,
        _ => path.match_indices('/').nth(depth - 1).map_or(path.len(), |(i, _)| i + 1),
    }
}

struct Paths {
    /// Every path, concatenated; path `i` ends at `ends[i]`.
    text: String,
    ends: Vec<usize>,
    /// Indexes of the shown paths, in folded-path order.
    kept: Vec<usize>,
    /// The input was already in folded-path order, so a folder's first kept path is its
    /// first-seen one.
    sorted: bool,
}

impl Paths {
    fn path(&self, index: usize) -> &str {
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        &self.text[start..self.ends[index]]
    }

    fn folded(&self, index: usize) -> Cow<'_, str> {
        let path = self.path(index);
        if path.bytes().any(|b| !b.is_ascii() || b.is_ascii_uppercase()) {
            Cow::Owned(fold(path))
        } else {
            Cow::Borrowed(path)
        }
    }
}

/// A virtual folder hierarchy built lazily: a folder's children are found when it is listed, by
/// binary search over the paths in folded order, so only expanded folders cost anything.
#[derive(Clone)]
pub struct DataTree {
    paths: Arc<Paths>,
    cache: Option<(BTreeSet<String>, String, Vec<DataRow>)>,
}

/// A listed child: its row path, entry, and for a folder the `kept` range it spans.
type Child = (String, Option<usize>, std::ops::Range<usize>);

impl DataTree {
    pub fn new(paths: Vec<String>, cancel: &CancelToken) -> Result<Self> {
        Self::filtered(paths, |_| true, cancel)
    }

    /// Like [`DataTree::new`], but only paths whose index passes `keep` appear; entry indices still
    /// refer to `paths`.
    pub fn filtered<S: AsRef<str>>(
        paths: impl IntoIterator<Item = S>,
        keep: impl Fn(usize) -> bool,
        cancel: &CancelToken,
    ) -> Result<Self> {
        let mut text = String::new();
        let mut ends = Vec::new();
        let mut kept = Vec::new();
        for (index, path) in paths.into_iter().enumerate() {
            if index.is_multiple_of(4096) {
                cancel.check()?;
            }
            text.push_str(path.as_ref());
            ends.push(text.len());
            if keep(index) {
                kept.push(index);
            }
        }
        cancel.check()?;
        let mut paths = Paths { text, ends, kept, sorted: true };
        paths.sorted = paths.kept.windows(2).all(|pair| cmp_folded(paths.path(pair[0]), paths.path(pair[1])).is_le());
        if !paths.sorted {
            let mut kept = std::mem::take(&mut paths.kept);
            kept.sort_by_cached_key(|&index| fold(paths.path(index)));
            paths.kept = kept;
        }
        Ok(Self {
            paths: Arc::new(paths),
            cache: None,
        })
    }

    /// The children of the folder spanning `range` of `kept`, `depth` levels down, labelled under
    /// `parent`: folders first, then files, each in folded order.
    fn children(&self, range: std::ops::Range<usize>, depth: usize, parent: &str) -> Vec<Child> {
        let paths = &*self.paths;
        let (mut folders, mut files) = (Vec::<Child>::new(), Vec::<Child>::new());
        let mut at = range.start;
        while at < range.end {
            let index = paths.kept[at];
            let path = paths.path(index);
            let start = segment_start(path, depth);
            let Some(length) = path[start..].find('/') else {
                files.push((path.to_owned(), Some(index), at..at + 1));
                at += 1;
                continue;
            };
            let prefix = format!("{}/", fold(&path[..start + length]));
            let end = at + paths.kept[at..range.end].partition_point(|&i| paths.folded(i).starts_with(&prefix));
            let first = if paths.sorted { index } else { paths.kept[at..end].iter().copied().min().expect("a folder holds its path") };
            let first = paths.path(first);
            let start = segment_start(first, depth);
            let segment = &first[start..start + first[start..].find('/').expect("a folder path continues")];
            let label = if parent.is_empty() { segment.to_owned() } else { format!("{parent}/{segment}") };
            folders.push((label, None, at..end));
            at = end;
        }
        folders.sort_by_cached_key(|(label, ..)| fold(label));
        folders.extend(files);
        folders
    }

    pub fn visible(&mut self, expanded: &[String], query: &str) -> &[DataRow] {
        let expanded = expanded.iter().map(|p| fold(p)).collect::<BTreeSet<_>>();
        let query = fold(query);
        let hit = self
            .cache
            .as_ref()
            .is_some_and(|(previous, text, _)| previous == &expanded && text == &query);
        if !hit {
            let rows = self.rows(&expanded, &query);
            self.cache = Some((expanded, query, rows));
        }
        &self.cache.as_ref().expect("cache filled above").2
    }

    fn rows(&self, expanded: &BTreeSet<String>, query: &str) -> Vec<DataRow> {
        let paths = &*self.paths;
        let mut included = BTreeSet::new();
        if !query.is_empty() {
            for index in 0..paths.ends.len() {
                let folded = paths.folded(index);
                if folded.contains(query) {
                    for (end, _) in folded.match_indices('/') {
                        included.insert(folded[..end].to_owned());
                    }
                    included.insert(folded.into_owned());
                }
            }
        }
        let mut rows = Vec::new();
        let push = |stack: &mut Vec<_>, children: Vec<Child>, depth: usize| {
            stack.extend(children.into_iter().rev().map(|(path, entry, range)| (path, entry, range, depth)));
        };
        let mut stack = Vec::new();
        push(&mut stack, self.children(0..paths.kept.len(), 0, ""), 0);
        while let Some((path, entry, range, depth)) = stack.pop() {
            if !query.is_empty() && !included.contains(&fold(&path)) {
                continue;
            }
            if entry.is_none() && (!query.is_empty() || expanded.contains(&fold(&path))) {
                push(&mut stack, self.children(range, depth + 1, &path), depth + 1);
            }
            rows.push(DataRow { path, depth, entry });
        }
        rows
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub id: String,
    pub name: String,
    pub group: String,
    pub priority: i64,
    pub separator: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub key: String,
    pub name: String,
    pub depth: usize,
    pub row: Option<TreeRow>,
    pub children: Vec<Node>,
    pub priority: i64,
    pub count: usize,
}

struct Slot {
    node: Node,
    children: Vec<usize>,
}

pub struct ModTree {
    pub roots: Vec<Node>,
}

impl ModTree {
    pub fn build(all: &[TreeRow], matching: &[TreeRow]) -> Self {
        let mut separators = BTreeMap::new();
        let mut priorities = BTreeMap::<String, i64>::new();
        for row in all {
            if row.separator && !row.group.is_empty() {
                separators.insert(row.group.clone(), row);
            }
            if !row.group.is_empty() {
                let parts = row.group.split('/').collect::<Vec<_>>();
                for end in 1..=parts.len() {
                    priorities
                        .entry(parts[..end].join("/"))
                        .and_modify(|v| *v = (*v).min(row.priority))
                        .or_insert(row.priority);
                }
            }
        }
        let mut roots = Vec::new();
        let mut groups = BTreeMap::<String, usize>::new();
        let mut slots = Vec::<Slot>::new();
        let mut push = |slots: &mut Vec<Slot>, node: Node, parent: Option<usize>| {
            let index = slots.len();
            slots.push(Slot {
                node,
                children: Vec::new(),
            });
            match parent {
                Some(parent) => slots[parent].children.push(index),
                None => roots.push(index),
            }
            index
        };
        for row in matching {
            let mut parent: Option<usize> = None;
            let mut path = String::new();
            let parts = if row.group.is_empty() {
                Vec::new()
            } else {
                row.group.split('/').collect::<Vec<_>>()
            };
            for (depth, name) in parts.iter().enumerate() {
                path = format!("{path}/{name}").trim_matches('/').to_string();
                let index = match groups.get(&path) {
                    Some(index) => *index,
                    None => {
                        let node = Node {
                            key: format!("group:{path}"),
                            name: name.to_string(),
                            depth,
                            row: separators.get(&path).map(|r| (*r).clone()),
                            children: Vec::new(),
                            priority: *priorities.get(&path).unwrap_or(&row.priority),
                            count: 0,
                        };
                        let index = push(&mut slots, node, parent);
                        groups.insert(path.clone(), index);
                        index
                    }
                };
                if !row.separator {
                    slots[index].node.count += 1;
                }
                parent = Some(index);
            }
            if !row.separator {
                let node = Node {
                    key: row.id.clone(),
                    name: row.name.clone(),
                    depth: parts.len(),
                    row: Some(row.clone()),
                    children: Vec::new(),
                    priority: row.priority,
                    count: 0,
                };
                push(&mut slots, node, parent);
            }
        }
        fn order(indices: &mut [usize], slots: &[Slot]) {
            let is_group = |i: usize| slots[i].node.key.starts_with("group:");
            let mut groups = indices
                .iter()
                .copied()
                .filter(|i| is_group(*i))
                .collect::<Vec<_>>();
            groups.sort_by(|a, b| {
                (slots[*a].node.priority, &slots[*a].node.key)
                    .cmp(&(slots[*b].node.priority, &slots[*b].node.key))
            });
            let mut groups = groups.into_iter();
            for index in indices {
                if is_group(*index) {
                    *index = groups.next().expect("one sorted group per group slot");
                }
            }
        }
        order(&mut roots, &slots);
        for index in 0..slots.len() {
            let mut children = std::mem::take(&mut slots[index].children);
            order(&mut children, &slots);
            slots[index].children = children;
        }
        fn materialize(index: usize, slots: &[Slot]) -> Node {
            let slot = &slots[index];
            Node {
                children: slot
                    .children
                    .iter()
                    .map(|i| materialize(*i, slots))
                    .collect(),
                ..slot.node.clone()
            }
        }
        Self {
            roots: roots.iter().map(|i| materialize(*i, &slots)).collect(),
        }
    }

    /// The group node at a `a/b/c` path.
    pub fn group(&self, path: &str) -> Option<&Node> {
        fn find<'a>(nodes: &'a [Node], key: &str) -> Option<&'a Node> {
            nodes
                .iter()
                .find_map(|n| (n.key == key).then_some(n).or_else(|| find(&n.children, key)))
        }
        find(&self.roots, &format!("group:{path}"))
    }

    /// Depth-first rows; a closed node hides its children unless `reveal` is set.
    pub fn visible(&self, closed: &BTreeSet<String>, reveal: bool) -> Vec<&Node> {
        let mut result = Vec::new();
        let mut stack: Vec<&Node> = self.roots.iter().rev().collect();
        while let Some(node) = stack.pop() {
            if reveal || !closed.contains(&node.key) {
                stack.extend(node.children.iter().rev());
            }
            result.push(node);
        }
        result
    }
}

#[cfg(test)]
mod filtered_tests {
    use super::*;

    #[test]
    fn filtered_tree_omits_rejected_paths_and_keeps_indices() {
        let paths = vec!["Meshes/a.nif".to_string(), "Bak/b.nif".to_string(), "meshes/c.nif".to_string()];
        let mut tree = DataTree::filtered(paths, |i| i != 1, &CancelToken::new()).unwrap();
        let rows = tree.visible(&["meshes".to_string()], "");
        assert_eq!(rows.iter().filter(|r| r.entry.is_none()).count(), 1, "only the Meshes folder");
        assert_eq!(rows.iter().filter_map(|r| r.entry).collect::<Vec<_>>(), vec![0, 2]);
    }
}
