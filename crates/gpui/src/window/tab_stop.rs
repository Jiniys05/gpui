use std::fmt::Debug;

use gpui_util::collections::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use crate::scene::{BufferRetention, shrink_map, shrink_vec};
use crate::{FocusHandle, FocusId, window::DeferredDrawId};

#[derive(Debug, Default)]
struct TabStopRetention {
    insertion_history: BufferRetention,
    by_id: BufferRetention,
    nodes: BufferRetention,
}

/// Represents a collection of focus handles using the tab-index APIs.
///
/// Every focusable element is inserted on every frame, while the tab order is only needed
/// when the user moves focus with tab. Record just the operations during paint and
/// build the sorted paths on the first navigation after an insertion.
#[derive(Debug, Default)]
pub(super) struct TabStopMap {
    insertion_history: Vec<TabStopOperation>,
    /// Before sorting, counting uses only the set of seen IDs. After sorting, each ID
    /// maps to the index of its most recent insertion in `nodes`.
    by_id: FxHashMap<FocusId, usize>,
    nodes: Vec<TabStopNode>,
    sorted: bool,
    retention: TabStopRetention,
}

#[derive(Debug, Clone)]
pub(super) enum TabStopOperation {
    Insert(FocusHandle),
    /// The focus handle of the element that began the current group.
    InsertContainer(FocusHandle),
    Group(TabIndex),
    GroupEnd,
    /// The place of a deferred draw in the element tree. Its tab stops, recorded elsewhere
    /// between `DeferredStart` and `DeferredEnd`, belong to the group that is open here.
    Deferred(DeferredDrawId),
    DeferredStart(DeferredDrawId),
    DeferredEnd,
    /// What follows is drawn over everything before it, which Tab can no longer reach.
    Cover,
}

impl TabStopOperation {
    fn focus_handle(&self) -> Option<&FocusHandle> {
        match self {
            TabStopOperation::Insert(focus_handle)
            | TabStopOperation::InsertContainer(focus_handle) => Some(focus_handle),
            TabStopOperation::Group(_)
            | TabStopOperation::GroupEnd
            | TabStopOperation::Deferred(_)
            | TabStopOperation::DeferredStart(_)
            | TabStopOperation::DeferredEnd
            | TabStopOperation::Cover => None,
        }
    }
}

type TabIndex = isize;

#[derive(Debug, Default, PartialEq, Eq, Clone, Ord, PartialOrd)]
struct TabStopPath {
    // A leaf and a group cannot share an insertion position. Distinct paths therefore
    // differ before either reaches the unused slots in this prefix.
    prefix: [TabStopPathSegment; 3],
    rest: Box<[TabStopPathSegment]>,
}

/// A tab index, then the position in `insertion_history` that keeps siblings with
/// equal tab indices apart and in insertion order.
type TabStopPathSegment = (TabIndex, usize);

#[derive(Clone, Debug, Default)]
struct TabStopNode {
    /// Path to access the node in the tree
    /// The final node in the list is a leaf node corresponding to an actual focus handle,
    /// all other nodes are group nodes
    path: TabStopPath,
    /// index into the backing array of nodes. Corresponds to insertion order
    node_insertion_index: usize,

    /// Whether this node is a tab stop
    tab_stop: bool,
}

impl Ord for TabStopNode {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let Self {
            path,
            node_insertion_index,
            tab_stop: _,
        } = self;
        path.cmp(&other.path)
            .then(node_insertion_index.cmp(&other.node_insertion_index))
    }
}

impl PartialEq for TabStopNode {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for TabStopNode {}

impl PartialOrd for TabStopNode {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(&other))
    }
}

impl TabStopMap {
    pub(super) fn insert(&mut self, focus_handle: FocusHandle) {
        self.sorted = false;
        self.insertion_history
            .push(TabStopOperation::Insert(focus_handle));
    }

    /// The container comes before every tab stop inside its group, whatever their indices.
    fn insert_container(&mut self, focus_handle: FocusHandle) {
        self.sorted = false;
        self.insertion_history
            .push(TabStopOperation::InsertContainer(focus_handle));
    }

    pub(super) fn begin_group(&mut self, tab_index: isize) {
        self.insertion_history
            .push(TabStopOperation::Group(tab_index));
    }

    pub(super) fn end_group(&mut self) {
        self.insertion_history.push(TabStopOperation::GroupEnd);
    }

    fn cover(&mut self) {
        self.sorted = false;
        self.insertion_history.push(TabStopOperation::Cover);
    }

    pub(super) fn clear(&mut self) {
        let used_history = self.insertion_history.len();
        let used_by_id = self.by_id.len();
        let used_nodes = self.nodes.len();
        self.insertion_history.clear();
        self.by_id.clear();
        self.nodes.clear();
        self.sorted = false;
        shrink_vec(
            &mut self.insertion_history,
            &mut self.retention.insertion_history,
            used_history,
        );
        shrink_map(&mut self.by_id, &mut self.retention.by_id, used_by_id);
        shrink_vec(&mut self.nodes, &mut self.retention.nodes, used_nodes);
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.insertion_history.capacity() * size_of::<TabStopOperation>()
            + self.by_id.capacity() * size_of::<(FocusId, usize)>()
            + self.nodes.capacity() * size_of::<TabStopNode>()
    }

    pub(super) fn next(&mut self, focused_id: Option<&FocusId>) -> Option<FocusHandle> {
        self.ensure_sorted();
        let start = focused_id
            .and_then(|id| self.by_id.get(id))
            .map_or(0, |position| position + 1);
        let node = self.nodes[start..]
            .iter()
            .chain(&self.nodes[..start])
            .find(|node| node.tab_stop)?;
        self.focus_handle_for_order(node)
    }

    pub(super) fn prev(&mut self, focused_id: Option<&FocusId>) -> Option<FocusHandle> {
        self.ensure_sorted();
        let end = focused_id
            .and_then(|id| self.by_id.get(id).copied())
            .unwrap_or(self.nodes.len());
        let node = self.nodes[..end]
            .iter()
            .rev()
            .chain(self.nodes[end..].iter().rev())
            .find(|node| node.tab_stop)?;
        self.focus_handle_for_order(node)
    }

    fn ensure_sorted(&mut self) {
        if self.sorted {
            return;
        }
        self.nodes.clear();
        let history = self.insertion_history.as_slice();
        let uncovered = history
            .iter()
            .rposition(|op| matches!(op, TabStopOperation::Cover))
            .map_or(0, |index| index + 1);
        let placed_draws = history[uncovered..]
            .iter()
            .filter_map(|op| match op {
                TabStopOperation::Deferred(draw_id) => Some(*draw_id),
                _ => None,
            })
            .collect::<FxHashSet<_>>();
        // A deferred draw can be painted before the one it is nested in, so the tab stops of
        // each are added once the group at its place is known.
        let mut deferred_ranges = FxHashMap::default();
        let mut pending_draws = Vec::new();
        let mut group = SmallVec::<[TabStopPathSegment; 3]>::new();
        let mut range = uncovered..history.len();
        loop {
            let Some(index) = range.next() else {
                let next =
                    std::iter::from_fn(|| pending_draws.pop()).find_map(|(draw_id, draw_group)| {
                        Some((deferred_ranges.remove(&draw_id)?, draw_group))
                    });
                let Some((next_range, next_group)) = next else {
                    break;
                };
                range = next_range;
                group = next_group;
                continue;
            };
            let op = &history[index];
            match op {
                TabStopOperation::Deferred(draw_id) => {
                    pending_draws.push((*draw_id, group.clone()));
                }
                TabStopOperation::DeferredStart(draw_id) if placed_draws.contains(draw_id) => {
                    let end = history[range.clone()]
                        .iter()
                        .position(|op| matches!(op, TabStopOperation::DeferredEnd))
                        .map_or(range.end, |offset| range.start + offset);
                    deferred_ranges.insert(*draw_id, range.start..end);
                    range.start = end;
                }
                TabStopOperation::DeferredStart(_)
                | TabStopOperation::DeferredEnd
                | TabStopOperation::Cover => {}
                TabStopOperation::Group(tab_index) => group.push((*tab_index, index)),
                TabStopOperation::GroupEnd => {
                    group.pop();
                }
                TabStopOperation::Insert(handle) | TabStopOperation::InsertContainer(handle) => {
                    let tab_index = match op {
                        TabStopOperation::InsertContainer(_) => TabIndex::MIN,
                        _ => handle.tab_index,
                    };
                    let leaf = (tab_index, index);
                    let prefix = std::array::from_fn(|i| group.get(i).copied().unwrap_or(leaf));
                    let rest = if group.len() >= prefix.len() {
                        group.push(leaf);
                        let rest = group[prefix.len()..].into();
                        group.pop();
                        rest
                    } else {
                        Box::default()
                    };
                    self.nodes.push(TabStopNode {
                        path: TabStopPath { prefix, rest },
                        node_insertion_index: index,
                        tab_stop: handle.tab_stop,
                    });
                }
            }
        }
        // Nodes never compare equal, since their insertion indices differ, so an unstable
        // sort gives the same order as a stable one without allocating a scratch buffer.
        self.nodes.sort_unstable();
        self.by_id.clear();
        for position in 0..self.nodes.len() {
            let node = &self.nodes[position];
            let Some(focus_handle) = self
                .insertion_history
                .get(node.node_insertion_index)
                .and_then(TabStopOperation::focus_handle)
            else {
                continue;
            };
            let latest = self.by_id.entry(focus_handle.id).or_insert(position);
            if *latest != position {
                let older = if self.nodes[*latest].node_insertion_index < node.node_insertion_index
                {
                    std::mem::replace(latest, position)
                } else {
                    position
                };
                self.nodes[older].tab_stop = false;
            }
        }
        self.sorted = true;
    }

    pub(super) fn apply(&mut self, op: &TabStopOperation) {
        match op {
            TabStopOperation::Insert(focus_handle) => self.insert(focus_handle.clone()),
            TabStopOperation::InsertContainer(focus_handle) => {
                self.insert_container(focus_handle.clone())
            }
            TabStopOperation::Group(tab_index) => self.begin_group(*tab_index),
            TabStopOperation::GroupEnd => self.end_group(),
            TabStopOperation::Deferred(_)
            | TabStopOperation::DeferredStart(_)
            | TabStopOperation::DeferredEnd => self.insertion_history.push(op.clone()),
            TabStopOperation::Cover => self.cover(),
        }
    }

    pub(super) fn tab_stop_count(&mut self) -> usize {
        if !self.sorted {
            self.by_id.clear();
            let mut count = 0;
            for (index, op) in self.insertion_history.iter().enumerate().rev() {
                if matches!(op, TabStopOperation::Cover) {
                    break;
                }
                if let Some(handle) = op.focus_handle()
                    && self.by_id.insert(handle.id, index).is_none()
                    && handle.tab_stop
                {
                    count += 1;
                }
            }
            return count;
        }
        self.by_id
            .values()
            .filter(|index| self.nodes.get(**index).is_some_and(|node| node.tab_stop))
            .count()
    }

    fn focus_handle_for_order(&self, order: &TabStopNode) -> Option<FocusHandle> {
        let handle = self.insertion_history[order.node_insertion_index].focus_handle();
        debug_assert!(
            handle.is_some(),
            "The order node did not correspond to an element, this is a GPUI bug"
        );
        handle.cloned()
    }

    #[cfg(test)]
    pub(super) fn snapshot(
        &self,
        focus_index: impl Fn(FocusId) -> Option<usize>,
    ) -> Vec<TabStopSnapshot> {
        self.insertion_history
            .iter()
            .map(|op| match op {
                TabStopOperation::Insert(handle) | TabStopOperation::InsertContainer(handle) => {
                    TabStopSnapshot::Insert(
                        focus_index(handle.id),
                        handle.tab_index,
                        handle.tab_stop,
                    )
                }
                TabStopOperation::Group(index) => TabStopSnapshot::Group(*index),
                TabStopOperation::GroupEnd => TabStopSnapshot::End,
                TabStopOperation::Deferred(_) => TabStopSnapshot::Deferred,
                TabStopOperation::DeferredStart(_) => TabStopSnapshot::DeferredStart,
                TabStopOperation::DeferredEnd => TabStopSnapshot::DeferredEnd,
                TabStopOperation::Cover => TabStopSnapshot::Cover,
            })
            .collect()
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) enum TabStopSnapshot {
    Group(isize),
    End,
    Deferred,
    DeferredStart,
    DeferredEnd,
    Cover,
    Insert(Option<usize>, isize, bool),
}

#[cfg(test)]
mod tests {
    use itertools::Itertools as _;

    use super::{TabStopMap, TabStopOperation};
    use crate::{FocusHandle, FocusId, focus::FocusRegistry, window::DeferredDrawId};

    #[test]
    fn test_tab_handles() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();

        let focus_handles = [
            focus_map.allocate().tab_stop(true).tab_index(0),
            focus_map.allocate().tab_stop(true).tab_index(1),
            focus_map.allocate().tab_stop(true).tab_index(1),
            focus_map.allocate(),
            focus_map.allocate().tab_index(2),
            focus_map.allocate().tab_stop(true).tab_index(0),
            focus_map.allocate().tab_stop(true).tab_index(2),
        ];

        for handle in focus_handles.iter() {
            tab_index_map.insert(handle.clone());
        }
        let expected = [
            focus_handles[0].clone(),
            focus_handles[5].clone(),
            focus_handles[1].clone(),
            focus_handles[2].clone(),
            focus_handles[6].clone(),
        ];

        let mut prev = None;
        let mut found = vec![];
        for _ in 0..expected.len() {
            let handle = tab_index_map.next(prev.as_ref()).unwrap();
            prev = Some(handle.id);
            found.push(handle.id);
        }

        assert_eq!(
            found,
            expected.iter().map(|handle| handle.id).collect::<Vec<_>>()
        );

        // Select first tab index if no handle is currently focused.
        assert_eq!(tab_index_map.next(None), Some(expected[0].clone()));
        // Select last tab index if no handle is currently focused.
        assert_eq!(tab_index_map.prev(None), expected.last().cloned(),);

        assert_eq!(
            tab_index_map.next(Some(&expected[0].id)),
            Some(expected[1].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[1].id)),
            Some(expected[2].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[2].id)),
            Some(expected[3].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[3].id)),
            Some(expected[4].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[4].id)),
            Some(expected[0].clone())
        );

        // prev
        assert_eq!(tab_index_map.prev(None), Some(expected[4].clone()));
        assert_eq!(
            tab_index_map.prev(Some(&expected[0].id)),
            Some(expected[4].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[1].id)),
            Some(expected[0].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[2].id)),
            Some(expected[1].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[3].id)),
            Some(expected[2].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[4].id)),
            Some(expected[3].clone())
        );
    }

    #[test]
    fn test_tab_non_stop_filtering() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();

        // Check that we can query next from a non-stop tab
        let tab_non_stop_1 = focus_map.allocate().tab_stop(false).tab_index(1);
        let tab_stop_2 = focus_map.allocate().tab_stop(true).tab_index(2);
        tab_index_map.insert(tab_non_stop_1.clone());
        tab_index_map.insert(tab_stop_2.clone());
        let result = tab_index_map.next(Some(&tab_non_stop_1.id)).unwrap();
        assert_eq!(result.id, tab_stop_2.id);

        // Check that we skip over non-stop tabs
        let tab_stop_0 = focus_map.allocate().tab_stop(true).tab_index(0);
        let tab_non_stop_0 = focus_map.allocate().tab_stop(false).tab_index(0);
        tab_index_map.insert(tab_stop_0.clone());
        tab_index_map.insert(tab_non_stop_0);
        let result = tab_index_map.next(Some(&tab_stop_0.id)).unwrap();
        assert_eq!(result.id, tab_stop_2.id);
    }

    #[must_use]
    struct TabStopMapTest {
        tab_map: TabStopMap,
        focus_map: FocusRegistry,
        expected: Vec<(usize, FocusId)>,
    }

    impl TabStopMapTest {
        #[must_use]
        fn new() -> Self {
            Self {
                tab_map: TabStopMap::default(),
                focus_map: FocusRegistry::default(),
                expected: Vec::default(),
            }
        }

        #[must_use]
        fn tab_non_stop(mut self, index: isize) -> Self {
            let handle = self.focus_map.allocate().tab_stop(false).tab_index(index);
            self.tab_map.insert(handle);
            self
        }

        #[must_use]
        fn tab_stop(mut self, index: isize, expected: usize) -> Self {
            let handle = self.focus_map.allocate().tab_stop(true).tab_index(index);
            self.expected.push((expected, handle.id));
            self.tab_map.insert(handle);
            self.expected.sort_by_key(|(expected, _)| *expected);
            self
        }

        #[must_use]
        fn tab_group(mut self, tab_index: isize, children: impl FnOnce(Self) -> Self) -> Self {
            self.tab_map.begin_group(tab_index);
            self = children(self);
            self.tab_map.end_group();
            self
        }

        fn traverse_tab_map(
            &mut self,
            traverse: impl Fn(&mut TabStopMap, Option<&FocusId>) -> Option<FocusHandle>,
        ) -> Vec<FocusId> {
            let mut last_focus_id = None;
            let mut found = vec![];
            for _ in 0..self.expected.len() {
                let handle = traverse(&mut self.tab_map, last_focus_id.as_ref()).unwrap();
                last_focus_id = Some(handle.id);
                found.push(handle.id);
            }
            found
        }

        fn assert(mut self) {
            let mut expected = self.expected.iter().map(|(_, id)| *id).collect_vec();

            // Check next order
            let forward_found = self.traverse_tab_map(|tab_map, prev| tab_map.next(prev));
            assert_eq!(forward_found, expected);

            // Test overflow. Last to first
            assert_eq!(
                self.tab_map
                    .next(forward_found.last())
                    .map(|handle| handle.id),
                expected.first().cloned()
            );

            // Check previous order
            let reversed_found = self.traverse_tab_map(|tab_map, prev| tab_map.prev(prev));
            expected.reverse();
            assert_eq!(reversed_found, expected);

            // Test overflow. First to last
            assert_eq!(
                self.tab_map
                    .prev(reversed_found.last())
                    .map(|handle| handle.id),
                expected.first().cloned(),
            );
        }
    }

    #[test]
    fn test_node_equality_agrees_with_ordering() {
        let tab_stop = super::TabStopNode {
            path: super::TabStopPath::default(),
            node_insertion_index: 0,
            tab_stop: true,
        };
        let non_tab_stop = super::TabStopNode {
            tab_stop: false,
            ..tab_stop.clone()
        };

        assert_eq!(tab_stop.cmp(&non_tab_stop), std::cmp::Ordering::Equal);
        assert_eq!(tab_stop, non_tab_stop);
    }

    #[test]
    fn test_insert_after_sorting() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();
        let second = focus_map.allocate().tab_stop(true).tab_index(1);
        let first = focus_map.allocate().tab_stop(true).tab_index(0);

        tab_index_map.insert(second.clone());
        assert_eq!(tab_index_map.next(None), Some(second.clone()));

        tab_index_map.insert(first.clone());
        assert_eq!(tab_index_map.tab_stop_count(), 2);
        assert_eq!(tab_index_map.next(None), Some(first.clone()));
        assert_eq!(tab_index_map.tab_stop_count(), 2);
        assert_eq!(tab_index_map.next(Some(&first.id)), Some(second.clone()));
        assert_eq!(tab_index_map.prev(Some(&first.id)), Some(second.clone()));

        tab_index_map.insert(first.tab_stop(false));
        assert_eq!(tab_index_map.tab_stop_count(), 1);
        assert_eq!(tab_index_map.next(None), Some(second));
        assert_eq!(tab_index_map.tab_stop_count(), 1);
    }

    #[test]
    fn test_cover_removes_previous_tab_stops_from_navigation() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();
        let covered = focus_map.allocate().tab_stop(true).tab_index(1);
        let first = focus_map.allocate().tab_stop(true).tab_index(0);
        let last = focus_map.allocate().tab_stop(true).tab_index(2);

        tab_index_map.begin_group(1);
        tab_index_map.begin_group(2);
        tab_index_map.insert(covered.clone());
        tab_index_map.apply(&TabStopOperation::Cover);
        tab_index_map.insert(first.clone());
        tab_index_map.insert(last.clone());
        tab_index_map.end_group();

        assert_eq!(
            tab_index_map
                .next(Some(&covered.id))
                .map(|handle| handle.id),
            Some(first.id)
        );
        assert_eq!(
            tab_index_map
                .prev(Some(&covered.id))
                .map(|handle| handle.id),
            Some(last.id)
        );
    }

    #[test]
    fn test_deferred_draw_placed_below_a_cover_keeps_its_tab_stops() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();
        let covered = focus_map.allocate().tab_stop(true);
        let deferred = focus_map.allocate().tab_stop(true);
        let last = focus_map.allocate().tab_stop(true).tab_index(1);
        let draw_id = DeferredDrawId::default();

        tab_index_map.begin_group(2);
        tab_index_map.insert(covered);
        tab_index_map.apply(&TabStopOperation::Deferred(draw_id));
        tab_index_map.end_group();
        tab_index_map.apply(&TabStopOperation::Cover);
        tab_index_map.insert(last.clone());
        tab_index_map.apply(&TabStopOperation::DeferredStart(draw_id));
        tab_index_map.insert(deferred.clone());
        tab_index_map.apply(&TabStopOperation::DeferredEnd);

        let first = tab_index_map.next(None).unwrap();
        assert_eq!(first.id, deferred.id);
        let second = tab_index_map.next(Some(&first.id)).unwrap();
        assert_eq!(second.id, last.id);
        let third = tab_index_map.next(Some(&second.id)).unwrap();
        assert_eq!(third.id, deferred.id);
    }

    #[test]
    fn test_cover_with_no_tab_stops_returns_none() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();
        let covered = focus_map.allocate().tab_stop(true).tab_index(1);

        tab_index_map.insert(covered.clone());
        tab_index_map.apply(&TabStopOperation::Cover);

        assert_eq!(tab_index_map.next(Some(&covered.id)), None);
        assert_eq!(tab_index_map.prev(Some(&covered.id)), None);
    }

    #[test]
    fn test_with_disabled_tab_stop() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_non_stop(1)
            .tab_stop(2, 1)
            .tab_stop(3, 2)
            .assert();
    }

    #[test]
    fn test_with_multiple_disabled_tab_stops() {
        TabStopMapTest::new()
            .tab_non_stop(0)
            .tab_stop(1, 0)
            .tab_non_stop(3)
            .tab_stop(3, 1)
            .tab_non_stop(4)
            .assert();
    }

    #[test]
    fn test_tab_group_functionality() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(0, 1)
            .tab_group(2, |t| t.tab_stop(0, 2).tab_stop(1, 3))
            .tab_stop(3, 4)
            .tab_stop(4, 5)
            .assert()
    }

    #[test]
    fn test_sibling_groups() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(1, 1)
            .tab_group(2, |test| test.tab_stop(0, 2).tab_stop(1, 3))
            .tab_stop(3, 4)
            .tab_stop(4, 5)
            .tab_group(6, |test| test.tab_stop(0, 6).tab_stop(1, 7))
            .tab_stop(7, 8)
            .tab_stop(8, 9)
            .assert();
    }

    #[test]
    fn test_equal_tab_indices_keep_insertion_order() {
        TabStopMapTest::new()
            .tab_group(0, |t| t.tab_stop(0, 0).tab_stop(1, 1))
            .tab_group(0, |t| t.tab_stop(0, 2).tab_stop(1, 3))
            .tab_stop(0, 4)
            .assert();
    }

    #[test]
    fn test_nested_group() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(1, 1)
            .tab_group(2, |t| {
                t.tab_group(0, |t| t.tab_stop(0, 2).tab_stop(1, 3))
                    .tab_stop(1, 4)
            })
            .tab_stop(3, 5)
            .tab_stop(4, 6)
            .assert();
    }

    #[test]
    fn test_sibling_nested_groups() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(1, 1)
            .tab_group(2, |builder| {
                builder
                    .tab_stop(0, 2)
                    .tab_stop(2, 5)
                    .tab_group(1, |builder| builder.tab_stop(0, 3).tab_stop(1, 4))
                    .tab_group(3, |builder| builder.tab_stop(0, 6).tab_stop(1, 7))
            })
            .tab_stop(3, 8)
            .tab_stop(4, 9)
            .assert();
    }

    #[test]
    fn test_sibling_nested_groups_out_of_order() {
        TabStopMapTest::new()
            .tab_stop(9, 9)
            .tab_stop(8, 8)
            .tab_group(7, |builder| {
                builder
                    .tab_stop(0, 2)
                    .tab_stop(2, 5)
                    .tab_group(3, |builder| builder.tab_stop(1, 7).tab_stop(0, 6))
                    .tab_group(1, |builder| builder.tab_stop(0, 3).tab_stop(1, 4))
            })
            .tab_stop(3, 0)
            .tab_stop(4, 1)
            .assert();
    }

    #[test]
    fn buffers_shrink_after_sustained_low_usage() {
        let registry = FocusRegistry::default();
        let handles: Vec<_> = (0..2_000)
            .map(|_| registry.allocate().tab_stop(true))
            .collect();
        let mut map = TabStopMap::default();
        for handle in &handles {
            map.insert(handle.clone());
        }
        assert!(map.next(None).is_some());
        let peak_bytes = map.allocated_bytes();
        assert!(peak_bytes > 200 * 1024, "expected large peak: {peak_bytes}");

        map.clear();
        for _ in 0..63 {
            map.insert(handles[0].clone());
            map.clear();
            assert_eq!(map.allocated_bytes(), peak_bytes);
        }

        map.insert(handles[0].clone());
        map.clear();
        let shrunk_bytes = map.allocated_bytes();
        assert!(
            shrunk_bytes <= 16 * 1024,
            "expected buffers to shrink from {peak_bytes}, got {shrunk_bytes}"
        );
        map.insert(handles[0].clone());
        map.insert(handles[1].clone());
        assert_eq!(map.next(None).as_ref().map(|h| h.id), Some(handles[0].id));
        assert_eq!(
            map.next(Some(&handles[0].id)).as_ref().map(|h| h.id),
            Some(handles[1].id)
        );
    }
}
