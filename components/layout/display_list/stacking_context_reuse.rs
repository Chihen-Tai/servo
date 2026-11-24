/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Reusing the parts of a [`super::StackingContextTree`] that belong to unchanged fragment
//! subtrees when the tree is built again.
//!
//! The tree is updated in place. Its scroll tree and clip store only grow while it lives, so
//! the ids that a subtree's fragments and stacking contexts hold stay valid. Each [`BoxFragment`]
//! of a large enough subtree records what building the subtree produced: the stacking contexts
//! it added to its parent, the scroll tree nodes and clips it created, and the inputs that came
//! from outside the subtree. When the next build reaches the same fragment with the same inputs,
//! the recorded stacking contexts are added again and the subtree is not visited.
//!
//! A reused `Arc<BoxFragment>` has the children it had: layout only places reused fragments
//! into new parents. What can change below it in place is the style of a fragment, which layout
//! reports as a dirty node (with all its flat tree ancestors; a recorded subtree is not reused
//! once its root's node was dirty after the recording build), and the fragment that an
//! absolutely positioned placeholder points to, which is checked here.
//!
//! Scroll tree nodes and clips equal to existing ones get the existing ids, so that a subtree
//! rebuilt around unchanged descendants hands them the same containing block ids. A scroll
//! container's previous scroll node is made inert when it gets a new one. Nothing else is
//! removed: once the tree has grown to twice its size when it was new, the next build starts
//! a new tree.

use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::{Arc, Weak};

use app_units::Au;
use paint_api::display_list::{ScrollTree, SpatialTreeNodeInfo};
use servo_base::id::ScrollTreeNodeId;
use webrender_api::ExternalScrollId;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use style::dom::OpaqueNode;
use webrender_api::units::LayoutRect;

use super::{
    ContainerTimingRoots, ContainingBlock, ContainingBlockInfo, FragmentTextDecoration,
    StackingContext, StackingContextParentInfo,
};
use crate::cell::ArcRefCell;
use crate::fragment_tree::{BoxFragment, Fragment, HoistedSharedFragment};
use crate::geom::PhysicalRect;
use crate::style_ext::ComputedValuesExt;
use style::computed_values::position::T as Position;

/// Subtrees with fewer fragments than this are rebuilt with their parent.
const MIN_REUSABLE_FRAGMENTS: usize = 2;

/// Everything a subtree's part of the stacking context tree depends on that comes from
/// outside the subtree, apart from what [`ReusableSubtree::placeholders`] and
/// [`ReusableSubtree::root_scroll_rect`] cover.
#[derive(Clone, PartialEq)]
pub(crate) struct ReuseKey {
    for_non_absolute_descendants: ContainingBlock,
    for_absolute_descendants: Option<ContainingBlock>,
    for_absolute_and_fixed_descendants: ContainingBlock,
    text_decorations: Rc<Vec<FragmentTextDecoration>>,
    participates_in_a_3d_rendering_context: bool,
    perspective_node: Option<servo_base::id::ScrollTreeNodeId>,
    container_timing_roots: ContainerTimingRoots,
    rect: PhysicalRect<Au>,
    style: SameStyle,
}

/// A style, compared by identity.
#[derive(Clone)]
struct SameStyle(servo_arc::Arc<style::properties::ComputedValues>);

impl PartialEq for SameStyle {
    fn eq(&self, other: &Self) -> bool {
        servo_arc::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl ReuseKey {
    pub(crate) fn new(
        fragment: &BoxFragment,
        containing_block_info: &ContainingBlockInfo,
        parent_info: &StackingContextParentInfo,
    ) -> Self {
        Self {
            for_non_absolute_descendants: containing_block_info
                .for_non_absolute_descendants
                .clone(),
            for_absolute_descendants: containing_block_info.for_absolute_descendants.cloned(),
            for_absolute_and_fixed_descendants: containing_block_info
                .for_absolute_and_fixed_descendants
                .clone(),
            text_decorations: parent_info.text_decorations.clone(),
            participates_in_a_3d_rendering_context: parent_info
                .participates_in_a_3d_rendering_context,
            perspective_node: parent_info.perspective_node,
            container_timing_roots: parent_info.container_timing_roots.clone(),
            rect: fragment.base.rect(),
            style: SameStyle(fragment.style().clone()),
        }
    }
}

pub(super) fn rect_values(rect: &LayoutRect) -> [f32; 4] {
    [rect.min.x, rect.min.y, rect.max.x, rect.max.y]
}

/// Whether two scroll tree nodes do the same, apart from the scroll offset.
fn same_node_info(a: &SpatialTreeNodeInfo, b: &SpatialTreeNodeInfo) -> bool {
    match (a, b) {
        (SpatialTreeNodeInfo::ReferenceFrame(a), SpatialTreeNodeInfo::ReferenceFrame(b)) => {
            a.origin == b.origin &&
                a.frame_origin_for_query == b.frame_origin_for_query &&
                a.transform_style == b.transform_style &&
                a.kind == b.kind &&
                a.transform.to_transform() == b.transform.to_transform()
        },
        (SpatialTreeNodeInfo::Scroll(a), SpatialTreeNodeInfo::Scroll(b)) => {
            a.external_id == b.external_id &&
                a.content_rect == b.content_rect &&
                a.clip_rect == b.clip_rect &&
                a.scroll_sensitivity == b.scroll_sensitivity &&
                a.touch_action == b.touch_action
        },
        (SpatialTreeNodeInfo::Sticky(a), SpatialTreeNodeInfo::Sticky(b)) => {
            a.frame_rect == b.frame_rect &&
                a.margins == b.margins &&
                a.vertical_offset_bounds == b.vertical_offset_bounds &&
                a.horizontal_offset_bounds == b.horizontal_offset_bounds
        },
        _ => false,
    }
}

/// An absolutely positioned placeholder met while building a subtree, with the fragment it
/// pointed to. The hoisted fragment is laid out by its containing block, which may be outside
/// the subtree.
struct PlaceholderRecord {
    shared: ArcRefCell<HoistedSharedFragment>,
    fragment: Arc<BoxFragment>,
    rect: PhysicalRect<Au>,
}

impl PlaceholderRecord {
    fn is_current(&self) -> bool {
        match self.shared.borrow().fragment.as_ref() {
            Some(Fragment::Box(fragment)) => {
                Arc::ptr_eq(fragment, &self.fragment) && fragment.base.rect() == self.rect
            },
            _ => false,
        }
    }
}

struct ReusableSubtree {
    /// Keeps the address of the fragment from being reused while this entry exists.
    fragment: Weak<BoxFragment>,
    key: ReuseKey,
    /// The stacking contexts the subtree added to its parent stacking context, in order.
    pushed: Vec<Rc<StackingContext>>,
    /// Absolutely positioned placeholders in the subtree, not counting those of `nested`.
    placeholders: Vec<PlaceholderRecord>,
    /// The root scroll node's content rectangle, which sticky frames depend on, if the subtree
    /// (not counting `nested`) has any.
    root_scroll_rect: Option<LayoutRect>,
    /// The closest recorded subtrees below this one that have placeholders or sticky frames.
    nested: Vec<usize>,
    fragment_count: usize,
    /// The build that recorded this subtree.
    generation: u32,
}

impl ReusableSubtree {
    fn has_inputs(&self) -> bool {
        !self.placeholders.is_empty() || self.root_scroll_rect.is_some() || !self.nested.is_empty()
    }
}

#[derive(Default)]
struct BuildFrame {
    pushed_start: usize,
    fragment_count: usize,
    nested: Vec<usize>,
    placeholders: Vec<PlaceholderRecord>,
    sticky: bool,
}

/// Counters of one build, for logging and tests.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReuseStatistics {
    pub reused_subtrees: usize,
    pub reused_fragments: usize,
    pub built_fragments: usize,
    pub dirty: usize,
    pub unrecorded: usize,
    pub other_inputs: usize,
    pub changed_inputs: usize,
}

#[derive(Default)]
pub(crate) struct SubtreeReuse {
    pub(crate) enabled: bool,
    entries: FxHashMap<usize, ReusableSubtree>,
    frames: Vec<BuildFrame>,
    /// The last build before which each node's fragments may have changed in place.
    dirty_since: FxHashMap<OpaqueNode, u32>,
    generation: u32,
    root_scroll_rect: LayoutRect,
    /// Scroll tree nodes by contents, see [`Self::scroll_tree_node_key`].
    nodes_by_value: FxHashMap<u64, Vec<usize>>,
    /// The scroll node of each scroll container.
    scroll_nodes: FxHashMap<ExternalScrollId, usize>,
    retired_nodes: FxHashSet<usize>,
    /// Sizes after the last build from scratch; the tree is replaced once it has grown much
    /// beyond them, which drops what no longer belongs to the document.
    initial_sizes: Option<(usize, usize, usize)>,
    needs_new_tree: bool,
    pub(crate) statistics: ReuseStatistics,
}

impl SubtreeReuse {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Default::default()
        }
    }

    /// Whether the tree has to be replaced by a new one instead of being updated.
    pub(crate) fn needs_new_tree(&self) -> bool {
        !self.enabled || self.needs_new_tree
    }

    pub(crate) fn begin(&mut self, dirty_nodes: FxHashSet<OpaqueNode>, root_scroll_rect: LayoutRect) {
        self.generation += 1;
        for node in dirty_nodes {
            self.dirty_since.insert(node, self.generation);
        }
        self.root_scroll_rect = root_scroll_rect;
        self.statistics = Default::default();
        self.frames.clear();
        if self.enabled {
            self.frames.push(BuildFrame::default());
        }
    }

    fn building(&self) -> bool {
        !self.frames.is_empty()
    }

    pub(crate) fn count_fragment(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.fragment_count += 1;
            self.statistics.built_fragments += 1;
        }
    }

    pub(crate) fn note_sticky(&mut self) {
        if let Some(frame) = self.frames.last_mut() {
            frame.sticky = true;
        }
    }

    pub(crate) fn note_placeholder(
        &mut self,
        shared: &ArcRefCell<HoistedSharedFragment>,
        fragment: &Arc<BoxFragment>,
    ) {
        if let Some(frame) = self.frames.last_mut() {
            frame.placeholders.push(PlaceholderRecord {
                shared: shared.clone(),
                fragment: fragment.clone(),
                rect: fragment.base.rect(),
            });
        }
    }

    /// The key to build `fragment` with, if its subtree can be recorded or reused.
    pub(crate) fn key_for(
        &self,
        fragment: &BoxFragment,
        containing_block_info: &ContainingBlockInfo,
        parent_info: &StackingContextParentInfo,
    ) -> Option<ReuseKey> {
        if !self.building() {
            return None;
        }
        fragment.base.tag?;
        Some(ReuseKey::new(fragment, containing_block_info, parent_info))
    }

    /// If the subtree of `fragment` is unchanged and built with the same inputs as when it
    /// was recorded, add what it added before to `parent` and return true.
    pub(crate) fn try_reuse(
        &mut self,
        fragment: &Arc<BoxFragment>,
        key: &ReuseKey,
        parent: &mut StackingContext,
    ) -> bool {
        let Some(tag) = fragment.base.tag else {
            return false;
        };
        let address = Arc::as_ptr(fragment) as usize;
        let Some(entry) = self.entries.get(&address) else {
            self.statistics.unrecorded += 1;
            return false;
        };
        if self
            .dirty_since
            .get(&tag.node)
            .is_some_and(|generation| *generation > entry.generation)
        {
            self.statistics.dirty += 1;
            return false;
        }
        if !entry.fragment.ptr_eq(&Arc::downgrade(fragment)) || entry.key != *key {
            self.statistics.other_inputs += 1;
            return false;
        }
        if entry.has_inputs() && !self.inputs_unchanged(address) {
            self.statistics.changed_inputs += 1;
            return false;
        }

        parent.children.extend(entry.pushed.iter().cloned());
        let fragment_count = entry.fragment_count;
        let has_inputs = entry.has_inputs();
        self.statistics.reused_subtrees += 1;
        self.statistics.reused_fragments += fragment_count;
        let frame = self.frames.last_mut().expect("Should be building");
        frame.fragment_count += fragment_count;
        if has_inputs {
            frame.nested.push(address);
        }
        true
    }

    /// Check the inputs of a recorded subtree that can change without its root fragment or
    /// any node in it changing.
    fn inputs_unchanged(&self, address: usize) -> bool {
        let mut stack = vec![address];
        while let Some(address) = stack.pop() {
            let Some(entry) = self.entries.get(&address) else {
                return false;
            };
            if entry
                .root_scroll_rect
                .is_some_and(|rect| rect != self.root_scroll_rect) ||
                !entry.placeholders.iter().all(PlaceholderRecord::is_current)
            {
                return false;
            }
            stack.extend(entry.nested.iter().copied());
        }
        true
    }

    /// The hash under which a scroll tree node is looked up to be shared with equal ones,
    /// if nodes are shared.
    pub(crate) fn scroll_tree_node_key(
        &self,
        parent: ScrollTreeNodeId,
        info: &SpatialTreeNodeInfo,
    ) -> Option<u64> {
        if !self.enabled {
            return None;
        }
        let mut hasher = FxHasher::default();
        parent.index.hash(&mut hasher);
        let values = match info {
            SpatialTreeNodeInfo::ReferenceFrame(info) => {
                for value in info.transform.to_transform().to_array() {
                    value.to_bits().hash(&mut hasher);
                }
                [
                    info.origin.x,
                    info.origin.y,
                    info.frame_origin_for_query.x,
                    info.frame_origin_for_query.y,
                ]
            },
            SpatialTreeNodeInfo::Scroll(info) => rect_values(&info.clip_rect),
            SpatialTreeNodeInfo::Sticky(info) => rect_values(&info.frame_rect),
        };
        for value in values {
            value.to_bits().hash(&mut hasher);
        }
        Some(hasher.finish())
    }

    pub(crate) fn existing_scroll_tree_node(
        &self,
        scroll_tree: &ScrollTree,
        key: u64,
        parent: ScrollTreeNodeId,
        info: &SpatialTreeNodeInfo,
    ) -> Option<ScrollTreeNodeId> {
        let index = *self.nodes_by_value.get(&key)?.iter().find(|index| {
            !self.retired_nodes.contains(index) &&
                scroll_tree.nodes[**index].parent == Some(parent) &&
                same_node_info(&scroll_tree.nodes[**index].info, info)
        })?;
        Some(ScrollTreeNodeId { index })
    }

    /// Remember a new node. A new scroll node replaces the previous node of its scroll
    /// container, which is retired, and takes over its scroll offset.
    pub(crate) fn insert_scroll_tree_node(
        &mut self,
        scroll_tree: &mut ScrollTree,
        key: u64,
        id: ScrollTreeNodeId,
    ) {
        self.nodes_by_value.entry(key).or_default().push(id.index);
        let Some(external_id) = scroll_tree.get_node(id).external_id() else {
            return;
        };
        if let Some(old) = self.scroll_nodes.insert(external_id, id.index) &&
            self.retired_nodes.insert(old) &&
            let Some((_, offset)) = scroll_tree.retire_node(ScrollTreeNodeId { index: old })
        {
            scroll_tree.restore_scroll_offset(id, offset);
        }
    }

    pub(crate) fn begin_subtree(&mut self, pushed: usize) {
        self.frames.push(BuildFrame {
            pushed_start: pushed,
            ..Default::default()
        });
    }

    pub(crate) fn end_subtree(
        &mut self,
        fragment: &Arc<BoxFragment>,
        key: ReuseKey,
        parent: &StackingContext,
    ) {
        let mut frame = self.frames.pop().expect("Should have begun a subtree");
        // A placeholder whose containing block is in this subtree cannot change while
        // the subtree does not.
        let style = fragment.style();
        if style.establishes_containing_block_for_all_descendants(fragment.base.flags) {
            frame.placeholders.clear();
        } else if style.establishes_containing_block_for_absolute_descendants(fragment.base.flags) {
            frame.placeholders.retain(|placeholder| {
                placeholder.fragment.style().get_box().position == Position::Fixed
            });
        }
        drop(style);
        let parent_frame = self.frames.last_mut().expect("Should have a root frame");
        parent_frame.fragment_count += frame.fragment_count;
        let address = Arc::as_ptr(fragment) as usize;
        if frame.fragment_count < MIN_REUSABLE_FRAGMENTS {
            parent_frame.nested.extend(frame.nested);
            parent_frame.placeholders.extend(frame.placeholders);
            parent_frame.sticky |= frame.sticky;
            self.entries.remove(&address);
            return;
        }

        let entry = ReusableSubtree {
            fragment: Arc::downgrade(fragment),
            key,
            pushed: parent.children[frame.pushed_start..].to_vec(),
            placeholders: frame.placeholders,
            root_scroll_rect: frame.sticky.then_some(self.root_scroll_rect),
            nested: frame.nested,
            fragment_count: frame.fragment_count,
            generation: self.generation,
        };
        if entry.has_inputs() {
            parent_frame.nested.push(address);
        }
        self.entries.insert(address, entry);
    }

    /// Decide whether the next build has to start a new tree.
    pub(crate) fn finish(&mut self, node_count: usize, clip_count: usize) {
        self.frames.clear();
        if !self.enabled {
            return;
        }
        let sizes = (node_count, clip_count, self.entries.len());
        let (nodes, clips, entries) = *self.initial_sizes.get_or_insert(sizes);
        self.needs_new_tree =
            sizes.0 > 2 * nodes + 64 || sizes.1 > 2 * clips + 64 || sizes.2 > 2 * entries + 256;
    }
}

/// A description of a stacking context tree and of the stacking context tree data stored on
/// the fragments it was built from, with ids replaced by descriptions of what they refer to,
/// so that a tree built in place can be compared with a new one.
pub(crate) fn canonical_form(
    tree: &super::StackingContextTree,
    fragment_tree: &crate::fragment_tree::FragmentTree,
) -> Vec<String> {
    use std::hash::{Hash, Hasher};

    use paint_api::display_list::SpatialTreeNodeInfo;
    use servo_base::id::ScrollTreeNodeId;

    use super::ClipId;

    let scroll_tree = &tree.paint_info.scroll_tree;
    let mut node_descriptions: Vec<u64> = Vec::with_capacity(scroll_tree.nodes.len());
    for node in &scroll_tree.nodes {
        let info = match &node.info {
            SpatialTreeNodeInfo::ReferenceFrame(info) => format!(
                "R {:?} {:?} {:?} {:?} {:?}",
                info.origin,
                info.frame_origin_for_query,
                info.transform_style,
                info.transform,
                info.kind
            ),
            SpatialTreeNodeInfo::Scroll(info) => format!(
                "S {:?} {:?} {:?} {:?} {:?} {:?}",
                info.external_id,
                info.content_rect,
                info.clip_rect,
                info.scroll_sensitivity,
                info.touch_action,
                info.offset
            ),
            SpatialTreeNodeInfo::Sticky(info) => format!(
                "T {:?} {:?} {:?} {:?}",
                info.frame_rect,
                info.margins,
                info.vertical_offset_bounds,
                info.horizontal_offset_bounds
            ),
        };
        let mut hasher = rustc_hash::FxHasher::default();
        info.hash(&mut hasher);
        node.parent
            .map(|parent| node_descriptions[parent.index])
            .hash(&mut hasher);
        node_descriptions.push(hasher.finish());
    }
    let node = |id: Option<ScrollTreeNodeId>| id.map(|id| node_descriptions[id.index]);

    let mut clip_descriptions: Vec<u64> = Vec::with_capacity(tree.clip_store.len());
    for clip in &tree.clip_store.clips {
        let mut hasher = rustc_hash::FxHasher::default();
        format!("{:?} {:?}", clip.radii, clip.rect).hash(&mut hasher);
        node_descriptions[clip.parent_scroll_node_id.index].hash(&mut hasher);
        (clip.parent_clip_id != ClipId::INVALID)
            .then(|| clip_descriptions[clip.parent_clip_id.0])
            .hash(&mut hasher);
        clip_descriptions.push(hasher.finish());
    }
    let clip = |id: Option<ClipId>| {
        id.filter(|id| *id != ClipId::INVALID)
            .map(|id| clip_descriptions[id.0])
    };

    let mut lines = Vec::new();
    fn stacking_context(
        lines: &mut Vec<String>,
        depth: usize,
        context: &StackingContext,
        node: &dyn Fn(Option<ScrollTreeNodeId>) -> Option<u64>,
        clip: &dyn Fn(Option<ClipId>) -> Option<u64>,
    ) {
        lines.push(format!(
            "{:depth$}SC {:?} {:?} z={} cb={:?} node={:?} clip={:?} decorations={:?} timing={:?} frame={:?} 3d={}",
            "",
            context.fragment().map(|fragment| Arc::as_ptr(fragment)),
            context.context_type,
            context.z_index,
            context.containing_block_origin,
            node(Some(context.scroll_tree_node_id)),
            clip(Some(context.clip_id)),
            context.text_decorations,
            context.container_timing_roots,
            context.reference_frame_info.as_ref().map(|info| (
                node(Some(info.parent_spatial_node_id)),
                clip(Some(info.captured_clip_id))
            )),
            context.participates_in_a_3d_rendering_context,
        ));
        for child in &context.children {
            stacking_context(lines, depth + 1, child, node, clip);
        }
    }
    stacking_context(&mut lines, 0, &tree.root_stacking_context, &node, &clip);

    fn fragment_lines(
        lines: &mut Vec<String>,
        fragment: &Fragment,
        node: &dyn Fn(Option<ScrollTreeNodeId>) -> Option<u64>,
        clip: &dyn Fn(Option<ClipId>) -> Option<u64>,
    ) {
        match fragment {
            Fragment::Box(box_fragment) | Fragment::Float(box_fragment) => {
                if box_fragment
                    .style()
                    .get_box()
                    .position
                    .is_absolutely_positioned()
                {
                    return;
                }
                box_fragment_lines(lines, box_fragment, node, clip);
            },
            Fragment::AbsoluteOrFixedPositionedPlaceholder(shared) => {
                if let Some(Fragment::Box(box_fragment)) = shared.borrow().fragment.as_ref() {
                    box_fragment_lines(lines, box_fragment, node, clip);
                }
            },
            Fragment::Positioning(positioning) => {
                lines.push(format!(
                    "P {:?} {:?} node={:?}",
                    Arc::as_ptr(positioning),
                    positioning.cumulative_parent_content_rect.get(),
                    node(positioning.spatial_tree_node.get()),
                ));
                for child in &positioning.children {
                    fragment_lines(lines, child, node, clip);
                }
            },
            _ => {},
        }
    }
    fn box_fragment_lines(
        lines: &mut Vec<String>,
        box_fragment: &Arc<BoxFragment>,
        node: &dyn Fn(Option<ScrollTreeNodeId>) -> Option<u64>,
        clip: &dyn Fn(Option<ClipId>) -> Option<u64>,
    ) {
        lines.push(format!(
            "B {:?} {:?} node={:?} generated={:?} {:?} sticky={:?}",
            Arc::as_ptr(box_fragment),
            box_fragment.cumulative_parent_content_rect.get(),
            node(box_fragment.spatial_tree_node.get()),
            node(box_fragment.generated_scroll_tree_node_id()),
            clip(box_fragment.generated_clip_id()),
            box_fragment.resolved_sticky_insets().map(|insets| format!("{:?}", **insets)),
        ));
        if box_fragment
            .base
            .flags
            .contains(crate::fragment_tree::FragmentFlags::IS_COLLAPSED)
        {
            return;
        }
        for child in &box_fragment.children {
            fragment_lines(lines, child, node, clip);
        }
    }
    if let Some(root) = fragment_tree.root_box_fragment() {
        box_fragment_lines(&mut lines, &root, &node, &clip);
    }
    lines
}

/// The paint bounds cached on the box fragments of `fragment_tree` for `generation`.
pub(crate) fn cached_paint_bounds(
    fragment_tree: &crate::fragment_tree::FragmentTree,
    generation: u32,
) -> Vec<(Arc<BoxFragment>, PhysicalRect<Au>)> {
    fn collect(
        fragment: &Fragment,
        generation: u32,
        out: &mut Vec<(Arc<BoxFragment>, PhysicalRect<Au>)>,
    ) {
        match fragment {
            Fragment::Box(box_fragment) | Fragment::Float(box_fragment) => {
                if let Some(bounds) = box_fragment.cached_paint_bounds(generation) {
                    out.push((box_fragment.clone(), bounds));
                }
                for child in &box_fragment.children {
                    collect(child, generation, out);
                }
            },
            Fragment::Positioning(positioning) => {
                for child in &positioning.children {
                    collect(child, generation, out);
                }
            },
            Fragment::LayoutRoot(root) => collect(&root.inner(), generation, out),
            _ => {},
        }
    }
    let mut out = Vec::new();
    if let Some(root) = fragment_tree.root_box_fragment() {
        collect(&Fragment::Box(root), generation, &mut out);
    }
    out
}

/// The stacking context tree data stored on all fragments of a fragment tree, so that building
/// another stacking context tree for comparison does not leave its ids on them.
pub(crate) struct FragmentDataSnapshot {
    boxes: Vec<(
        Arc<BoxFragment>,
        crate::fragment_tree::BoxFragmentStackingContextTreeData,
    )>,
    positioning: Vec<(
        Arc<crate::fragment_tree::PositioningFragment>,
        (
            PhysicalRect<Au>,
            Option<ScrollTreeNodeId>,
            u32,
            PhysicalRect<Au>,
        ),
    )>,
}

impl FragmentDataSnapshot {
    pub(crate) fn take(fragment_tree: &crate::fragment_tree::FragmentTree) -> Self {
        fn collect(fragment: &Fragment, snapshot: &mut FragmentDataSnapshot) {
            match fragment {
                Fragment::Box(box_fragment) | Fragment::Float(box_fragment) => {
                    snapshot
                        .boxes
                        .push((box_fragment.clone(), box_fragment.stacking_context_tree_data()));
                    for child in &box_fragment.children {
                        collect(child, snapshot);
                    }
                },
                Fragment::Positioning(positioning) => {
                    snapshot.positioning.push((
                        positioning.clone(),
                        positioning.stacking_context_tree_data(),
                    ));
                    for child in &positioning.children {
                        collect(child, snapshot);
                    }
                },
                Fragment::LayoutRoot(root) => collect(&root.inner(), snapshot),
                _ => {},
            }
        }
        let mut snapshot = Self {
            boxes: Vec::new(),
            positioning: Vec::new(),
        };
        for fragment in &fragment_tree.root_fragments {
            collect(fragment, &mut snapshot);
        }
        snapshot
    }

    pub(crate) fn restore(self) {
        for (fragment, data) in self.boxes {
            fragment.restore_stacking_context_tree_data(data);
        }
        for (fragment, data) in self.positioning {
            fragment.restore_stacking_context_tree_data(data);
        }
    }
}
