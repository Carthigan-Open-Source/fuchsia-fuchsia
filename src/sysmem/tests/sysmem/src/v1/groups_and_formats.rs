// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::helpers::{
    CollectionV1, GroupV1, INF, SAME_RIGHTS_U32, TokenV1, check_group_alive_v1,
    check_token_alive_v1, convert_token_to_collection_v1, create_group_under_token_v1,
    create_initial_token_v1, create_token_under_group_v1, create_token_under_token_v1,
    default_v1_constraints, natural_default_v1_constraints, set_min_camping_constraints_v1,
    set_picky_constraints_v1,
};
use fidl::endpoints::create_endpoints;
use fidl_fuchsia_sysmem as fsysmem;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use sysmem_test_common::{nanosleep_duration, serial_test_lock};

fn assert_wait_failed_with_status_or_peer_closed(
    wait_result: Result<(i32, fsysmem::BufferCollectionInfo2), fidl::Error>,
    expected_status: zx::Status,
) {
    match wait_result {
        Err(fidl::Error::ClientChannelClosed { epitaph, .. }) if epitaph.is_peer_closed() => {}
        Ok((status, _)) if status == expected_status.into_raw() => {}
        other => panic!(
            "expected PEER_CLOSED or {expected_status}, got {:?}",
            other.map(|(s, _)| zx::Status::ok(s))
        ),
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_prefers_first_child_v1() {
    let _serial = serial_test_lock();

    let first_child_size = zx::system_get_page_size() * 16;
    let second_child_size = zx::system_get_page_size() * 32;

    let root_token = create_initial_token_v1();
    let group = create_group_under_token_v1(&root_token);
    let child_0_token = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
    let child_1_token = create_token_under_group_v1(&group, SAME_RIGHTS_U32);

    let root = convert_token_to_collection_v1(root_token);
    let child_0 = convert_token_to_collection_v1(child_0_token);
    let child_1 = convert_token_to_collection_v1(child_1_token);
    root.set_constraints(false, &default_v1_constraints()).expect("root SetConstraints");
    set_picky_constraints_v1(&child_0, first_child_size);
    set_picky_constraints_v1(&child_1, second_child_size);

    group.all_children_present().expect("AllChildrenPresent");

    let (status1, info) =
        root.wait_for_buffers_allocated(INF).expect("root WaitForBuffersAllocated");
    zx::Status::ok(status1).expect("root WaitForBuffersAllocated status");
    assert_eq!(info.settings.buffer_settings.size_bytes, first_child_size);

    let (status2, info) =
        child_0.wait_for_buffers_allocated(INF).expect("child_0 WaitForBuffersAllocated");
    zx::Status::ok(status2).expect("child_0 WaitForBuffersAllocated status");
    assert_eq!(info.settings.buffer_settings.size_bytes, first_child_size);

    let wait_result3 = child_1.wait_for_buffers_allocated(INF);
    // Most clients calling this way won't get the epitaph; this test doesn't either.
    assert_wait_failed_with_status_or_peer_closed(wait_result3, zx::Status::NOT_SUPPORTED);
}

#[cfg_attr(test, test)]
pub(crate) fn group_close_before_children_set_constraints() {
    let _serial = serial_test_lock();

    let first_child_size = zx::system_get_page_size() * 16;
    let second_child_size = zx::system_get_page_size() * 32;

    let root_token = create_initial_token_v1();
    let (child_0_token, child_1_token) = {
        let group = create_group_under_token_v1(&root_token);
        let child_0_token = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
        let child_1_token = create_token_under_group_v1(&group, SAME_RIGHTS_U32);

        group.all_children_present().expect("AllChildrenPresent");
        group.close().expect("group Close");
        (child_0_token, child_1_token)
    };

    let root = convert_token_to_collection_v1(root_token);
    let child_0 = convert_token_to_collection_v1(child_0_token);
    let child_1 = convert_token_to_collection_v1(child_1_token);
    root.set_constraints(false, &default_v1_constraints()).expect("root SetConstraints");
    set_picky_constraints_v1(&child_0, first_child_size);
    set_picky_constraints_v1(&child_1, second_child_size);

    let (status1, info) =
        root.wait_for_buffers_allocated(INF).expect("root WaitForBuffersAllocated");
    zx::Status::ok(status1).expect("root WaitForBuffersAllocated status");
    assert_eq!(info.settings.buffer_settings.size_bytes, first_child_size);

    let (status2, info) =
        child_0.wait_for_buffers_allocated(INF).expect("child_0 WaitForBuffersAllocated");
    zx::Status::ok(status2).expect("child_0 WaitForBuffersAllocated status");
    assert_eq!(info.settings.buffer_settings.size_bytes, first_child_size);

    let wait_result3 = child_1.wait_for_buffers_allocated(INF);
    // Most clients calling this way won't get the epitaph; this test doesn't either.
    assert_wait_failed_with_status_or_peer_closed(wait_result3, zx::Status::NOT_SUPPORTED);
}

#[cfg_attr(test, test)]
pub(crate) fn group_priority_v1() {
    let _serial = serial_test_lock();

    enum PriorityItem {
        Token(TokenV1),
        Collection(CollectionV1),
        Group(GroupV1),
    }

    struct PriorityNode {
        parent: Option<usize>,
        children: Vec<usize>,
        // For a group, true means this group's direct child tokens all have is_camper true, and
        // false means the second (ordinal 1) child has is_camper false.
        //
        // For a token, true means this token will specify min_buffer_count_for_camping 1, and
        // false means this token will specify min_buffer_count_for_camping 0.
        is_camper: bool,
        item: Option<PriorityItem>,
        picked_group_dfs_preorder_ordinal: u32,
    }

    impl PriorityNode {
        fn is_group(&self) -> bool {
            matches!(self.item, Some(PriorityItem::Group(_)))
        }
    }

    struct PriorityTree {
        nodes: Vec<PriorityNode>,
        has_group_nodes: bool,
        un_picked_group_nodes: Vec<usize>,
        pre_groups_non_group_nodes: Vec<usize>,
        constraints_count: u32,
        root_node: usize,
    }

    impl PriorityTree {
        fn new(root_token: TokenV1) -> Self {
            let mut tree = Self {
                nodes: Vec::new(),
                has_group_nodes: false,
                un_picked_group_nodes: Vec::new(),
                pre_groups_non_group_nodes: Vec::new(),
                constraints_count: 0,
                root_node: 0,
            };
            tree.root_node = tree.create_node(None, PriorityItem::Token(root_token));
            tree
        }

        fn create_node(&mut self, parent: Option<usize>, item: PriorityItem) -> usize {
            let idx = self.nodes.len();
            let is_group = matches!(item, PriorityItem::Group(_));
            let mut is_parent_a_group = false;
            if let Some(parent_idx) = parent {
                self.nodes[parent_idx].children.push(idx);
                is_parent_a_group = self.nodes[parent_idx].is_group();
            }
            self.nodes.push(PriorityNode {
                parent,
                children: Vec::new(),
                is_camper: true,
                item: Some(item),
                picked_group_dfs_preorder_ordinal: 0,
            });
            if is_group {
                self.has_group_nodes = true;
                self.un_picked_group_nodes.push(idx);
            } else {
                // this condition works for tallying constraints count only because we don't have
                // nested groups in this test
                if !is_parent_a_group || self.nodes[parent.unwrap()].children.len() == 1 {
                    self.constraints_count += 1;
                }
            }
            if !self.has_group_nodes && !is_group {
                self.pre_groups_non_group_nodes.push(idx);
            }
            idx
        }

        // This has a bias toward having more nodes directly under nodes that existed for longer,
        // but that's fine.
        fn add_random_nodes(&mut self, prng: &mut StdRng, non_group_count: u32, group_count: u32) {
            for _ in 0..non_group_count {
                let parent_idx = (prng.random::<u32>() as usize) % self.nodes.len();
                let new_token = {
                    let Some(PriorityItem::Token(parent_token)) =
                        self.nodes[parent_idx].item.as_ref()
                    else {
                        panic!("expected token parent");
                    };
                    create_token_under_token_v1(parent_token)
                };
                self.create_node(Some(parent_idx), PriorityItem::Token(new_token));
            }
            for _ in 0..group_count {
                let parent_idx = self.pre_groups_non_group_nodes
                    [(prng.random::<u32>() as usize) % self.pre_groups_non_group_nodes.len()];
                let new_group = {
                    let Some(PriorityItem::Token(parent_token)) =
                        self.nodes[parent_idx].item.as_ref()
                    else {
                        panic!("expected pre-group token parent");
                    };
                    create_group_under_token_v1(parent_token)
                };
                let group_idx = self.create_node(Some(parent_idx), PriorityItem::Group(new_group));
                // a group must have at least one child so go ahead and add that child when we add
                // the group
                let child_token = {
                    let Some(PriorityItem::Group(group)) = self.nodes[group_idx].item.as_ref()
                    else {
                        panic!("expected group node");
                    };
                    create_token_under_group_v1(group, SAME_RIGHTS_U32)
                };
                self.create_node(Some(group_idx), PriorityItem::Token(child_token));
            }
        }

        fn pick_groups(&mut self, prng: &mut StdRng, pick_count: u32) {
            for _ in 0..pick_count {
                let which = (prng.random::<u32>() as usize) % self.un_picked_group_nodes.len();
                let group_idx = self.un_picked_group_nodes.remove(which);
                self.nodes[group_idx].is_camper = false;
                let child_token = {
                    let Some(PriorityItem::Group(group)) = self.nodes[group_idx].item.as_ref()
                    else {
                        panic!("expected group node");
                    };
                    create_token_under_group_v1(group, SAME_RIGHTS_U32)
                };
                let token_idx = self.create_node(Some(group_idx), PriorityItem::Token(child_token));
                self.nodes[token_idx].is_camper = false;
            }
        }

        fn set_picked_group_dfs_preorder_ordinals(&mut self) {
            struct StackLevel {
                node_idx: usize,
                next_child: usize,
            }
            let mut ordinal: u32 = 0;
            let mut stack = vec![StackLevel { node_idx: self.root_node, next_child: 0 }];
            while let Some(cur) = stack.last() {
                let node_idx = cur.node_idx;
                let next_child = cur.next_child;
                if next_child == 0 {
                    // visit
                    let node = &mut self.nodes[node_idx];
                    if node.is_group() && !node.is_camper {
                        node.picked_group_dfs_preorder_ordinal = ordinal;
                        ordinal += 1;
                    }
                }
                if next_child == self.nodes[node_idx].children.len() {
                    stack.pop();
                    continue;
                }
                let child_idx = self.nodes[node_idx].children[next_child];
                stack.last_mut().unwrap().next_child += 1;
                stack.push(StackLevel { node_idx: child_idx, next_child: 0 });
            }
        }

        fn finalize_nodes(&mut self) {
            let root_node = self.root_node;
            let max_buffer_count = self.constraints_count - 1;
            for (idx, node) in self.nodes.iter_mut().enumerate() {
                if node.is_group() {
                    let Some(PriorityItem::Group(group)) = node.item.as_ref() else {
                        panic!("expected group");
                    };
                    group.all_children_present().expect("AllChildrenPresent");
                } else {
                    let Some(PriorityItem::Token(token)) = node.item.take() else {
                        panic!("expected token");
                    };
                    let collection = convert_token_to_collection_v1(token);
                    let min_camping = if node.is_camper { 1 } else { 0 };
                    if idx == root_node {
                        set_min_camping_constraints_v1(&collection, min_camping, max_buffer_count);
                    } else {
                        set_min_camping_constraints_v1(&collection, min_camping, 0);
                    }
                    node.item = Some(PriorityItem::Collection(collection));
                }
            }
        }

        fn check_nodes(&self, pick_count: u32) {
            for node in &self.nodes {
                if node.is_group() {
                    continue;
                }
                let Some(PriorityItem::Collection(collection)) = node.item.as_ref() else {
                    panic!("expected collection");
                };
                let wait_result = collection.wait_for_buffers_allocated(INF);
                if !matches!(wait_result, Ok((zx::sys::ZX_OK, _))) {
                    let group_idx = node.parent.expect("failed node must have parent group");
                    let group = &self.nodes[group_idx];
                    assert!(!group.is_camper);
                    // Only the picked group enumerated last among the picked groups (in DFS
                    // pre-order) gives up on camping on a buffer by failing its camping child 0
                    // and using its non-camping child 1 instead. The picked groups with higher
                    // priority (more important) instead keep their camping child 0 and fail their
                    // non-camping child 1.
                    assert_eq!(
                        group.picked_group_dfs_preorder_ordinal < pick_count - 1,
                        !node.is_camper
                    );
                }
            }
        }
    }

    const ITERATIONS: u32 = 20;
    for _ in 0..ITERATIONS {
        // We determine which group is lowest priority according to sysmem by noticing which group
        // selects its ordinal 1 child instead of its ordinal 0 child. We force one group to pick the
        // ordinal 1 child by setting max_buffer_count to 1 buffer less than can be satisfied with
        // all ordinal 0 children which each specify min_buffer_count_for_camping 1. In contrast,
        // the ordinal 1 children specify min_buffer_count_for_camping 0, so selecting a single
        // ordinal 1 child is enough to succeed aggregation.
        let seed: u64 = rand::random();
        let mut prng = StdRng::seed_from_u64(seed);

        const GROUP_COUNT: u32 = 4;
        const NON_GROUP_COUNT: u32 = 12;
        const PICK_COUNT: u32 = 2;

        let mut tree = PriorityTree::new(create_initial_token_v1());
        tree.add_random_nodes(&mut prng, NON_GROUP_COUNT, GROUP_COUNT);
        tree.pick_groups(&mut prng, PICK_COUNT);
        tree.set_picked_group_dfs_preorder_ordinals();
        tree.finalize_nodes();
        tree.check_nodes(PICK_COUNT);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_mini_stress_v1() {
    let _serial = serial_test_lock();

    enum StressItem {
        Token(TokenV1),
        Collection(CollectionV1),
        Group(GroupV1),
    }

    struct StressNode {
        parent: Option<usize>,
        children: Vec<usize>,
        is_compatible: bool,
        item: Option<StressItem>,
        which_child: Option<usize>,
    }

    impl StressNode {
        fn is_group(&self) -> bool {
            matches!(self.item, Some(StressItem::Group(_)))
        }
    }

    struct StressTree {
        nodes: Vec<StressNode>,
    }

    impl StressTree {
        fn new(root_token: TokenV1) -> Self {
            let mut tree = Self { nodes: Vec::new() };
            tree.create_node(None, StressItem::Token(root_token));
            tree
        }

        fn create_node(&mut self, parent: Option<usize>, item: StressItem) -> usize {
            let idx = self.nodes.len();
            if let Some(parent_idx) = parent {
                self.nodes[parent_idx].children.push(idx);
            }
            self.nodes.push(StressNode {
                parent,
                children: Vec::new(),
                is_compatible: false,
                item: Some(item),
                which_child: None,
            });
            idx
        }

        // This has a bias toward having more nodes directly under nodes that existed for longer,
        // but that's fine.
        fn add_random_nodes(&mut self, prng: &mut StdRng, random_children_count: u32) {
            for _ in 0..random_children_count {
                let parent_idx = (prng.random::<u32>() as usize) % self.nodes.len();
                if self.nodes[parent_idx].is_group() {
                    let child_token = {
                        let Some(StressItem::Group(group)) = self.nodes[parent_idx].item.as_ref()
                        else {
                            panic!("expected group node");
                        };
                        create_token_under_group_v1(group, SAME_RIGHTS_U32)
                    };
                    self.create_node(Some(parent_idx), StressItem::Token(child_token));
                } else if prng.random::<u32>().is_multiple_of(2) {
                    let child_token = {
                        let Some(StressItem::Token(token)) = self.nodes[parent_idx].item.as_ref()
                        else {
                            panic!("expected token node");
                        };
                        create_token_under_token_v1(token)
                    };
                    self.create_node(Some(parent_idx), StressItem::Token(child_token));
                } else {
                    let new_group = {
                        let Some(StressItem::Token(token)) = self.nodes[parent_idx].item.as_ref()
                        else {
                            panic!("expected token node");
                        };
                        create_group_under_token_v1(token)
                    };
                    let group_idx =
                        self.create_node(Some(parent_idx), StressItem::Group(new_group));
                    // a group must have at least one child so go ahead and add that child when we
                    // add the group
                    let child_token = {
                        let Some(StressItem::Group(group)) = self.nodes[group_idx].item.as_ref()
                        else {
                            panic!("expected group node");
                        };
                        create_token_under_group_v1(group, SAME_RIGHTS_U32)
                    };
                    self.create_node(Some(group_idx), StressItem::Token(child_token));
                }
            }
        }

        fn select_group_children(&mut self, prng: &mut StdRng) {
            for node in &mut self.nodes {
                if !node.is_group() {
                    continue;
                }
                node.which_child = Some((prng.random::<u32>() as usize) % node.children.len());
            }
        }

        fn is_visible(&self, node_idx: usize) -> bool {
            let mut iter = node_idx;
            loop {
                let Some(parent_idx) = self.nodes[iter].parent else {
                    return true;
                };
                let parent = &self.nodes[parent_idx];
                if parent.is_group() {
                    let which_child = parent.which_child.expect("group must have which_child");
                    if parent.children[which_child] != iter {
                        return false;
                    }
                }
                iter = parent_idx;
            }
        }

        fn find_visible_nodes_and_mark_compatible(&mut self) {
            for idx in 0..self.nodes.len() {
                if !self.is_visible(idx) {
                    continue;
                }
                if self.nodes[idx].is_group() {
                    continue;
                }
                self.nodes[idx].is_compatible = true;
            }
        }

        fn finalize_nodes(&mut self, compatible_size: u32, incompatible_size: u32) {
            let ready_threads = AtomicU32::new(0);
            let threads_go = AtomicBool::new(false);
            let node_count = self.nodes.len() as u32;
            thread::scope(|scope| {
                for node in &mut self.nodes {
                    let ready_threads = &ready_threads;
                    let threads_go = &threads_go;
                    scope.spawn(move || {
                        ready_threads.fetch_add(1, Ordering::AcqRel);
                        while !threads_go.load(Ordering::Acquire) {
                            thread::yield_now();
                        }
                        if node.is_group() {
                            let Some(StressItem::Group(group)) = node.item.as_ref() else {
                                panic!("expected group");
                            };
                            group.all_children_present().expect("AllChildrenPresent");
                        } else {
                            let Some(StressItem::Token(token)) = node.item.take() else {
                                panic!("expected token");
                            };
                            let collection = convert_token_to_collection_v1(token);
                            let size = if node.is_compatible {
                                compatible_size
                            } else {
                                incompatible_size
                            };
                            set_picky_constraints_v1(&collection, size);
                            node.item = Some(StressItem::Collection(collection));
                        }
                    });
                }
                while ready_threads.load(Ordering::Acquire) != node_count {
                    thread::yield_now();
                }
                threads_go.store(true, Ordering::Release);
            });
        }

        fn check_nodes(&self, compatible_size: u32) {
            for node in &self.nodes {
                if node.is_group() {
                    continue;
                }
                let Some(StressItem::Collection(collection)) = node.item.as_ref() else {
                    panic!("expected collection");
                };
                let wait_result = collection.wait_for_buffers_allocated(INF);
                if !node.is_compatible {
                    assert_wait_failed_with_status_or_peer_closed(
                        wait_result,
                        zx::Status::NOT_SUPPORTED,
                    );
                    continue;
                }
                let (status, info) = wait_result.expect("compatible WaitForBuffersAllocated");
                zx::Status::ok(status).expect("compatible WaitForBuffersAllocated status");
                assert_eq!(info.settings.buffer_settings.size_bytes, compatible_size);
            }
        }
    }

    // In addition to some degree of stress, this tests whether sysmem can find the group child
    // selections that work, given various arrangements of tokens, groups, and constraints
    // compatibility / incompatibility.
    const ITERATIONS: u32 = 50;
    for _ in 0..ITERATIONS {
        let compatible_size = zx::system_get_page_size();
        let incompatible_size = 2 * zx::system_get_page_size();
        // We can't go too high here, since we allow groups, and all the groups could end up as
        // sibling groups whose child selections don't hide any of the other groups, leading to a
        // high number of group child selection combinations.
        //
        // Child 0 of a group doesn't count as a "random" child since every group must have at
        // least one child.
        const RANDOM_CHILDREN_COUNT: u32 = 6;

        let seed: u64 = rand::random();
        let mut prng = StdRng::seed_from_u64(seed);

        let mut tree = StressTree::new(create_initial_token_v1());
        tree.add_random_nodes(&mut prng, RANDOM_CHILDREN_COUNT);
        tree.select_group_children(&mut prng);
        tree.find_visible_nodes_and_mark_compatible();
        tree.finalize_nodes(compatible_size, incompatible_size);
        tree.check_nodes(compatible_size);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn skip_unreachable_child_selections_v1() {
    let _serial = serial_test_lock();

    let compatible_size = zx::system_get_page_size();
    let incompatible_size = 2 * zx::system_get_page_size();
    let mut incompatible_tokens: Vec<TokenV1> = Vec::new();
    let mut compatible_tokens: Vec<TokenV1> = Vec::new();
    let mut groups: Vec<GroupV1> = Vec::new();
    let mut collections: Vec<CollectionV1> = Vec::new();

    compatible_tokens.push(create_initial_token_v1());
    // Essentially counting to 2^63 would take too long and cause the test to time out. The fact
    // that the test doesn't time out shows that sysmem isn't trying all the unreachable child
    // selections.
    //
    // We use 63 instead of 64 to avoid hitting `MAX_GROUP_CHILD_COMBINATIONS`.
    //
    // While this sysmem behavior can help cut down on the amount of unnecessary work as sysmem is
    // enumerating through all potentially useful combinations of group child selections, this
    // behavior doesn't prevent constructing a bunch of sibling groups (unlike this test which uses
    // child groups) each with two options (for example) where only the right children can all
    // succeed (for example). In that case (and others with many reachable child selection
    // combinations) sysmem would be forced to give up after trying several group child combinations
    // instead of ever finding the highest priority combination that can succeed aggregation.
    for i in 0..63u32 {
        let cur_token = if i == 0 {
            &compatible_tokens[0]
        } else {
            incompatible_tokens.last().expect("previous next_token")
        };
        let group = create_group_under_token_v1(cur_token);
        // We create the next_token first, because we want to prefer the deeper sub-tree.
        let next_token = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
        incompatible_tokens.push(next_token);
        let shorter_child = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
        compatible_tokens.push(shorter_child);
        groups.push(group);
    }
    for token in compatible_tokens {
        let collection = convert_token_to_collection_v1(token);
        set_picky_constraints_v1(&collection, compatible_size);
        collections.push(collection);
    }
    for token in incompatible_tokens {
        let collection = convert_token_to_collection_v1(token);
        set_picky_constraints_v1(&collection, incompatible_size);
        collections.push(collection);
    }
    for group in &groups {
        group.all_children_present().expect("AllChildrenPresent");
    }
    // Only two collections will succeed - the root and the right child of the group directly under
    // the root.
    // Remove the success collections so we can conveniently iterate over the failed collections.
    let success_collections: Vec<CollectionV1> = collections.drain(0..2).collect();

    for collection in &success_collections {
        let (status, info) =
            collection.wait_for_buffers_allocated(INF).expect("WaitForBuffersAllocated");
        zx::Status::ok(status).expect("WaitForBuffersAllocated status");
        assert_eq!(info.settings.buffer_settings.size_bytes, compatible_size);
    }

    for collection in &collections {
        let wait_result = collection.wait_for_buffers_allocated(INF);
        assert_wait_failed_with_status_or_peer_closed(wait_result, zx::Status::NOT_SUPPORTED);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_child_selection_combination_count_limit_v1() {
    let _serial = serial_test_lock();

    let compatible_size = zx::system_get_page_size();
    let incompatible_size = 2 * zx::system_get_page_size();
    let mut incompatible_tokens: Vec<TokenV1> = Vec::new();
    let mut compatible_tokens: Vec<TokenV1> = Vec::new();
    let mut groups: Vec<GroupV1> = Vec::new();
    let mut collections: Vec<CollectionV1> = Vec::new();

    let root_token = create_initial_token_v1();
    // Essentially counting to 2^64 would take too long and cause the test to time out. The fact
    // that the test doesn't time out (and instead the logical allocation fails) shows that sysmem
    // isn't trying all the group child selections, by design.
    for _ in 0..64u32 {
        let group = create_group_under_token_v1(&root_token);
        let child_token_0 = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
        compatible_tokens.push(child_token_0);
        let child_token_1 = create_token_under_group_v1(&group, SAME_RIGHTS_U32);
        compatible_tokens.push(child_token_1);
        groups.push(group);
    }
    incompatible_tokens.push(root_token);

    for token in compatible_tokens {
        let collection = convert_token_to_collection_v1(token);
        set_picky_constraints_v1(&collection, compatible_size);
        collections.push(collection);
    }
    for token in incompatible_tokens {
        let collection = convert_token_to_collection_v1(token);
        set_picky_constraints_v1(&collection, incompatible_size);
        collections.push(collection);
    }
    for group in &groups {
        group.all_children_present().expect("AllChildrenPresent");
    }
    // Because the root has constraints that are incompatible with any group child token, the
    // logical allocation will fail (eventually). The fact that it fails in a duration that avoids
    // the test timing out is passing the test.
    for collection in &collections {
        // If we get stuck here, it means the test will time out, which is effectively a failure.
        let wait_result = collection.wait_for_buffers_allocated(INF);
        assert_wait_failed_with_status_or_peer_closed(wait_result, zx::Status::OUT_OF_RANGE);
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_create_children_sync_v1() {
    let _serial = serial_test_lock();

    for is_oddball_writable in [false, true] {
        let compatible_size = zx::system_get_page_size();
        let incompatible_size = 2 * zx::system_get_page_size();
        let root_token = create_initial_token_v1();
        let group = create_group_under_token_v1(&root_token);
        check_group_alive_v1(&group);

        const TOKEN_COUNT: usize = 16;
        let mut rights_attenuation_masks = [zx::Rights::SAME_RIGHTS; TOKEN_COUNT];
        const ODDBALL_INDEX: usize = TOKEN_COUNT / 2;
        if !is_oddball_writable {
            rights_attenuation_masks[ODDBALL_INDEX] = zx::Rights::all() & !zx::Rights::WRITE;
            assert_eq!(
                rights_attenuation_masks[ODDBALL_INDEX] & zx::Rights::WRITE,
                zx::Rights::empty()
            );
        }

        let child_token_clients =
            group.create_children_sync(&rights_attenuation_masks, INF).expect("CreateChildrenSync");
        let mut tokens: Vec<TokenV1> = child_token_clients
            .into_iter()
            .map(|token_client| TokenV1::new(token_client.into_channel()))
            .collect();
        tokens.push(root_token);
        let root_index = tokens.len() - 1;
        let is_root = |index: usize| index == root_index;
        let is_oddball = |index: usize| index == ODDBALL_INDEX;
        let is_compatible = |index: usize| is_oddball(index) || is_root(index);

        let collections: Vec<CollectionV1> =
            tokens.into_iter().map(convert_token_to_collection_v1).collect();
        for (index, collection) in collections.iter().enumerate() {
            let size = if is_compatible(index) { compatible_size } else { incompatible_size };
            set_picky_constraints_v1(collection, size);
        }

        group.all_children_present().expect("AllChildrenPresent");

        for (index, collection) in collections.iter().enumerate() {
            let wait_result = collection.wait_for_buffers_allocated(INF);
            if !is_compatible(index) {
                assert_wait_failed_with_status_or_peer_closed(
                    wait_result,
                    zx::Status::NOT_SUPPORTED,
                );
                continue;
            }
            let (status, info) = wait_result.expect("compatible WaitForBuffersAllocated");
            zx::Status::ok(status).expect("compatible WaitForBuffersAllocated status");
            // root and oddball both said min_buffer_count_for_camping 1
            assert_eq!(info.buffer_count, 2);
            assert_eq!(info.settings.buffer_settings.size_bytes, compatible_size);
            let vmo = info.buffers[0].vmo.as_ref().expect("buffer 0 vmo");
            let _basic_info = vmo.basic_info().expect("vmo basic_info");
            let data = [42u8];
            let write_result = vmo.write(&data, 0);
            if is_root(index) {
                write_result.expect("root vmo write");
            } else {
                assert!(is_oddball(index));
                if is_oddball_writable {
                    write_result.expect("writable oddball vmo write");
                } else {
                    assert_eq!(write_result, Err(zx::Status::ACCESS_DENIED));
                }
            }
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn set_verbose_logging_v1() {
    let _serial = serial_test_lock();

    // Verbose logging shouldn't have any observable effect via the sysmem protocols, so this test
    // mainly just checks that having verbose logging enabled for a failed allocation doesn't crash
    // sysmem. In addition, the log output during this test can be manually checked to make sure
    // it's significantly more verbose as intended.

    let root_token = create_initial_token_v1();
    root_token.set_verbose_logging().expect("SetVerboseLogging");
    let child_token = create_token_under_token_v1(&root_token);
    let child2_token = create_token_under_token_v1(&child_token);
    check_token_alive_v1(&child_token);
    check_token_alive_v1(&child2_token);

    let compatible_size = zx::system_get_page_size();
    let incompatible_size = 2 * zx::system_get_page_size();
    let root = convert_token_to_collection_v1(root_token);
    let child = convert_token_to_collection_v1(child_token);
    let child2 = convert_token_to_collection_v1(child2_token);
    set_picky_constraints_v1(&root, compatible_size);
    set_picky_constraints_v1(&child, incompatible_size);
    child2.set_constraints(false, &default_v1_constraints()).expect("child2 SetConstraints");

    assert_wait_failed_with_status_or_peer_closed(
        root.wait_for_buffers_allocated(INF),
        zx::Status::NOT_SUPPORTED,
    );
    assert_wait_failed_with_status_or_peer_closed(
        child.wait_for_buffers_allocated(INF),
        zx::Status::NOT_SUPPORTED,
    );
    assert_wait_failed_with_status_or_peer_closed(
        child2.wait_for_buffers_allocated(INF),
        zx::Status::NOT_SUPPORTED,
    );

    // Make sure sysmem is still alive.
    let check_token = create_initial_token_v1();
    check_token.sync(INF).expect("check_token Sync");
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_success_v1() {
    let _serial = serial_test_lock();

    let token1 = create_initial_token_v1();
    let token2 = create_token_under_token_v1(&token1);

    let collection1 = convert_token_to_collection_v1(token1);
    let collection2 = convert_token_to_collection_v1(token2);

    let mut c2 = natural_default_v1_constraints();
    c2.usage.cpu = fsysmem::CPU_USAGE_WRITE_OFTEN;
    c2.min_buffer_count_for_camping = 1;
    c2.has_buffer_memory_constraints = true;
    c2.buffer_memory_constraints.min_size_bytes = 1;
    c2.buffer_memory_constraints.max_size_bytes = 512 * 1024 * 1024;
    c2.image_format_constraints_count = 1;
    c2.image_format_constraints[0].color_spaces_count = 1;
    c2.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::Rec709;
    c2.image_format_constraints[0].min_coded_width = 32;
    c2.image_format_constraints[0].min_coded_height = 32;

    // clone / copy
    let mut c1 = c2;

    c1.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::DoNotCare;
    c2.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::Nv12;

    assert!(!c1.image_format_constraints[0].pixel_format.has_format_modifier);
    assert!(!c2.image_format_constraints[0].pixel_format.has_format_modifier);

    collection1.set_verbose_logging().expect("SetVerboseLogging");

    collection1.set_constraints(true, &c1).expect("collection1 SetConstraints");
    collection2.set_constraints(true, &c2).expect("collection2 SetConstraints");

    let (status1, info1) =
        collection1.wait_for_buffers_allocated(INF).expect("collection1 WaitForBuffersAllocated");
    let (status2, _info2) =
        collection2.wait_for_buffers_allocated(INF).expect("collection2 WaitForBuffersAllocated");

    zx::Status::ok(status1).expect("collection1 WaitForBuffersAllocated status");
    zx::Status::ok(status2).expect("collection2 WaitForBuffersAllocated status");

    assert_eq!(info1.buffer_count, 2);
    assert_eq!(
        info1.settings.image_format_constraints.pixel_format.type_,
        fsysmem::PixelFormatType::Nv12
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_multiple_pixel_formats_fails_v1() {
    let _serial = serial_test_lock();

    // pass 0 - verify success when single pixel format
    // pass 1 - verify failure when multiple pixel formats
    // pass 2 - verify failure when multiple pixel formats (Invalid variant)
    for pass in 0..3u32 {
        let token1 = create_initial_token_v1();
        let token2 = create_token_under_token_v1(&token1);

        let collection1 = convert_token_to_collection_v1(token1);
        let collection2 = convert_token_to_collection_v1(token2);

        let mut c2 = natural_default_v1_constraints();
        c2.usage.cpu = fsysmem::CPU_USAGE_WRITE_OFTEN;
        c2.min_buffer_count_for_camping = 1;
        c2.image_format_constraints_count = 1;
        c2.image_format_constraints[0].color_spaces_count = 1;
        c2.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::Rec709;
        c2.image_format_constraints[0].min_coded_width = 32;
        c2.image_format_constraints[0].min_coded_height = 32;

        // clone / copy
        let mut c1 = c2;

        // Setting two pixel_format values will intentionally cause failure.
        c1.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::DoNotCare;
        if pass != 0 {
            c1.image_format_constraints_count = 2;
            c1.image_format_constraints[1] = c1.image_format_constraints[0];
            match pass {
                1 => {
                    c1.image_format_constraints[1].pixel_format.type_ =
                        fsysmem::PixelFormatType::Nv12;
                }
                2 => {
                    c1.image_format_constraints[1].pixel_format.type_ =
                        fsysmem::PixelFormatType::Invalid;
                }
                _ => unreachable!(),
            }
        }

        c2.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::Nv12;

        collection2.set_constraints(true, &c2).expect("collection2 SetConstraints");
        collection1.set_constraints(true, &c1).expect("collection1 SetConstraints");

        let wait_result1 = collection1.wait_for_buffers_allocated(INF);
        let wait_result2 = collection2.wait_for_buffers_allocated(INF);

        if pass == 0 {
            let (status1, info1) = wait_result1.expect("collection1 WaitForBuffersAllocated");
            let (status2, _) = wait_result2.expect("collection2 WaitForBuffersAllocated");
            zx::Status::ok(status1).expect("collection1 status");
            zx::Status::ok(status2).expect("collection2 status");
            assert_eq!(
                info1.settings.image_format_constraints.pixel_format.type_,
                fsysmem::PixelFormatType::Nv12
            );
        } else {
            assert!(!matches!(wait_result1, Ok((zx::sys::ZX_OK, _))));
            assert!(!matches!(wait_result2, Ok((zx::sys::ZX_OK, _))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_unconstrained_fails_v1() {
    let _serial = serial_test_lock();

    // pass 0 - verify success when not all participants are unconstrained pixel format
    // pass 1 - verify failure when all participants are unconstrained pixel format
    for pass in 0..2u32 {
        let token1 = create_initial_token_v1();
        let token2 = create_token_under_token_v1(&token1);

        let collection1 = convert_token_to_collection_v1(token1);
        let collection2 = convert_token_to_collection_v1(token2);

        let mut c2 = natural_default_v1_constraints();
        c2.usage.cpu = fsysmem::CPU_USAGE_WRITE_OFTEN;
        c2.min_buffer_count_for_camping = 1;
        c2.image_format_constraints_count = 1;
        c2.image_format_constraints[0].color_spaces_count = 1;
        c2.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::Rec709;
        c2.image_format_constraints[0].min_coded_width = 32;
        c2.image_format_constraints[0].min_coded_height = 32;

        // clone / copy
        let mut c1 = c2;

        c1.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::DoNotCare;
        match pass {
            0 => {
                c2.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
            }
            1 => {
                // Not constraining the pixel format overall will intentionally cause failure.
                c2.image_format_constraints[0].pixel_format.type_ =
                    fsysmem::PixelFormatType::DoNotCare;
            }
            _ => unreachable!(),
        }

        collection1.set_constraints(true, &c1).expect("collection1 SetConstraints");
        collection2.set_constraints(true, &c2).expect("collection2 SetConstraints");

        let wait_result1 = collection1.wait_for_buffers_allocated(INF);
        let wait_result2 = collection2.wait_for_buffers_allocated(INF);

        if pass == 0 {
            let (status1, info1) = wait_result1.expect("collection1 WaitForBuffersAllocated");
            let (status2, _) = wait_result2.expect("collection2 WaitForBuffersAllocated");
            zx::Status::ok(status1).expect("collection1 status");
            zx::Status::ok(status2).expect("collection2 status");
            assert_eq!(
                info1.settings.image_format_constraints.pixel_format.type_,
                fsysmem::PixelFormatType::Nv12
            );
        } else {
            assert!(!matches!(wait_result1, Ok((zx::sys::ZX_OK, _))));
            assert!(!matches!(wait_result2, Ok((zx::sys::ZX_OK, _))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn color_space_do_not_care_success_v1() {
    let _serial = serial_test_lock();

    let token1 = create_initial_token_v1();
    let token2 = create_token_under_token_v1(&token1);

    let collection1 = convert_token_to_collection_v1(token1);
    let collection2 = convert_token_to_collection_v1(token2);

    let mut c2 = natural_default_v1_constraints();
    c2.usage.cpu = fsysmem::CPU_USAGE_WRITE_OFTEN;
    c2.min_buffer_count_for_camping = 1;
    c2.image_format_constraints_count = 1;
    c2.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
    c2.image_format_constraints[0].min_coded_width = 32;
    c2.image_format_constraints[0].min_coded_height = 32;

    // clone / copy
    let mut c1 = c2;

    c1.image_format_constraints[0].color_spaces_count = 1;
    c1.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::DoNotCare;

    c2.image_format_constraints[0].color_spaces_count = 1;
    c2.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::Rec709;

    collection1.set_constraints(true, &c1).expect("collection1 SetConstraints");
    collection2.set_constraints(true, &c2).expect("collection2 SetConstraints");

    let (status1, info1) =
        collection1.wait_for_buffers_allocated(INF).expect("collection1 WaitForBuffersAllocated");
    let (status2, _info2) =
        collection2.wait_for_buffers_allocated(INF).expect("collection2 WaitForBuffersAllocated");

    zx::Status::ok(status1).expect("collection1 WaitForBuffersAllocated status");
    zx::Status::ok(status2).expect("collection2 WaitForBuffersAllocated status");

    assert_eq!(info1.buffer_count, 2);
    assert_eq!(
        info1.settings.image_format_constraints.pixel_format.type_,
        fsysmem::PixelFormatType::Nv12
    );
    assert_eq!(
        info1.settings.image_format_constraints.color_space[0].type_,
        fsysmem::ColorSpaceType::Rec709
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_one_color_space_else_fails_v1() {
    let _serial = serial_test_lock();

    // In pass 0, c1 sets ColorSpaceType::DoNotCare as its single color space - in this pass we
    // expect success.
    //
    // In pass 1, c1 sets ColorSpaceType::DoNotCare but incorrectly sets more than 1 color space -
    // in this pass we expect failure.
    //
    // Pass 2 is a variant of pass 1 that sets the other color space to ColorSpaceType::Invalid
    // instead.
    for pass in 0..3u32 {
        let token1 = create_initial_token_v1();
        let token2 = create_token_under_token_v1(&token1);

        let collection1 = convert_token_to_collection_v1(token1);
        let collection2 = convert_token_to_collection_v1(token2);

        let mut c2 = natural_default_v1_constraints();
        c2.usage.cpu = fsysmem::CPU_USAGE_WRITE_OFTEN;
        c2.min_buffer_count_for_camping = 1;
        c2.image_format_constraints_count = 1;
        c2.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
        c2.image_format_constraints[0].min_coded_width = 32;
        c2.image_format_constraints[0].min_coded_height = 32;

        // clone / copy
        let mut c1 = c2;

        // Setting >= 2 color spaces where at least one is DoNotCare will trigger failure,
        // regardless of what the specific additional color space(s) are.
        match pass {
            0 => {
                c1.image_format_constraints[0].color_spaces_count = 1;
                c1.image_format_constraints[0].color_space[0].type_ =
                    fsysmem::ColorSpaceType::DoNotCare;
            }
            1 => {
                c1.image_format_constraints[0].color_spaces_count = 2;
                c1.image_format_constraints[0].color_space[0].type_ =
                    fsysmem::ColorSpaceType::DoNotCare;
                c1.image_format_constraints[0].color_space[1].type_ =
                    fsysmem::ColorSpaceType::Rec709;
            }
            2 => {
                c1.image_format_constraints[0].color_spaces_count = 2;
                c1.image_format_constraints[0].color_space[0].type_ =
                    fsysmem::ColorSpaceType::Invalid;
                c1.image_format_constraints[0].color_space[1].type_ =
                    fsysmem::ColorSpaceType::DoNotCare;
            }
            _ => unreachable!(),
        }

        c2.image_format_constraints[0].color_spaces_count = 1;
        c2.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::Rec709;

        collection1.set_constraints(true, &c1).expect("collection1 SetConstraints");
        collection2.set_constraints(true, &c2).expect("collection2 SetConstraints");

        let wait_result1 = collection1.wait_for_buffers_allocated(INF);
        let wait_result2 = collection2.wait_for_buffers_allocated(INF);

        if pass == 0 {
            let (status1, info1) = wait_result1.expect("collection1 WaitForBuffersAllocated");
            let (status2, _) = wait_result2.expect("collection2 WaitForBuffersAllocated");
            zx::Status::ok(status1).expect("collection1 status");
            zx::Status::ok(status2).expect("collection2 status");
            assert_eq!(
                info1.settings.image_format_constraints.color_space[0].type_,
                fsysmem::ColorSpaceType::Rec709
            );
        } else {
            assert!(!matches!(wait_result1, Ok((zx::sys::ZX_OK, _))));
            assert!(!matches!(wait_result2, Ok((zx::sys::ZX_OK, _))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn color_space_do_not_care_unconstrained_color_space_removes_pixel_format_v1() {
    let _serial = serial_test_lock();

    // In pass 0, we verify that with a participant (2) that does constrain the color space,
    // success.
    //
    // In pass 1, we verify that essentially "removing" the constraining participant (2) is enough
    // to cause a failure, despite participant 1 setting the same constraints it did in pass 0.
    //
    // This way, we know that the reason for the failure seen by participant 1 in pass 1 is the
    // lack of any participant that constrains the color space, not just a problem with constraints
    // set by participant 1 (in both passes).
    for pass in 0..2u32 {
        // Participant 2 is only created and used in pass 0, not pass 1.
        let token1 = create_initial_token_v1();
        let token2 = if pass == 0 { Some(create_token_under_token_v1(&token1)) } else { None };

        let collection1 = convert_token_to_collection_v1(token1);
        let collection2 = token2.map(convert_token_to_collection_v1);

        let mut c1 = natural_default_v1_constraints();
        c1.usage.cpu = fsysmem::CPU_USAGE_WRITE_OFTEN;
        c1.min_buffer_count_for_camping = 1;
        c1.image_format_constraints_count = 1;
        c1.image_format_constraints[0].pixel_format.type_ = fsysmem::PixelFormatType::Nv12;
        c1.image_format_constraints[0].min_coded_width = 32;
        c1.image_format_constraints[0].min_coded_height = 32;

        // clone / copy
        let mut c2 = c1;
        c1.image_format_constraints[0].color_spaces_count = 1;
        c1.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::DoNotCare;
        if pass == 0 {
            // c2 will constrain the color space (by setting a valid one here).
            c2.image_format_constraints[0].color_spaces_count = 1;
            c2.image_format_constraints[0].color_space[0].type_ = fsysmem::ColorSpaceType::Rec709;
        }

        collection1.set_constraints(true, &c1).expect("collection1 SetConstraints");
        if let Some(collection2) = &collection2 {
            collection2.set_constraints(true, &c2).expect("collection2 SetConstraints");
        }

        let wait_result1 = collection1.wait_for_buffers_allocated(INF);
        if pass == 0 {
            // Expected success because c2's constraining of the color space allows for c1's lack
            // of constraining of the color space.
            let (status1, info1) = wait_result1.expect("collection1 WaitForBuffersAllocated");
            zx::Status::ok(status1).expect("collection1 status");
            let (status2, _) = collection2
                .as_ref()
                .expect("collection2 in pass 0")
                .wait_for_buffers_allocated(INF)
                .expect("collection2 WaitForBuffersAllocated");
            zx::Status::ok(status2).expect("collection2 status");
            // May as well check that the color space is indeed Rec709, though this is also checked
            // by the color_space_do_not_care_success_v1 test above.
            assert_eq!(
                info1.settings.image_format_constraints.color_space[0].type_,
                fsysmem::ColorSpaceType::Rec709
            );
        } else {
            // Expect failed because c2's constraining of the color space is missing in pass 1,
            // leaving the color space completely unconstrained. By design, sysmem doesn't
            // arbitrarily select a color space when the color space is completely unconstrained
            // (at least for now).
            assert!(!matches!(wait_result1, Ok((zx::sys::ZX_OK, _))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn duplicate_sync_rights_attenuation_mask_zero_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v1();
    let rights_masks = [zx::Rights::NONE, zx::Rights::NONE];
    let duplicate_sync_result = parent.duplicate_sync(&rights_masks, INF);
    assert!(duplicate_sync_result.is_err());
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_collection_token_group_create_child_zero_attenuation_mask_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v1();
    let group = create_group_under_token_v1(&parent);
    // Keep `_child_client` alive so the failure observed on `parent` comes from the zero
    // attenuation mask rather than a client-side channel close.
    let (_child_client, child_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    let request = fsysmem::BufferCollectionTokenGroupCreateChildRequest {
        rights_attenuation_mask: Some(0),
        token_request: Some(child_server),
        ..Default::default()
    };
    // one-way, so no failure yet
    group.create_child(request).expect("CreateChild one-way send");
    // We shouldn't have to wait anywhere near this long, but to avoid flakes we
    // won't fail the test until it's very clear that sysmem hasn't failed the
    // buffer collection despite zero attenuation mask.
    const WAIT_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);
    let start_wait = zx::MonotonicInstant::get();
    loop {
        // give up after WAIT_DURATION
        assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
        if parent.sync(INF).is_ok() {
            // failure takes effect async; try again
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
        } else {
            // expected failure seen - pass
            break;
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_collection_token_group_create_children_zero_attenuation_mask_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v1();
    let group = create_group_under_token_v1(&parent);
    let rights_masks = [zx::Rights::NONE, zx::Rights::NONE];
    let create_sync_result = group.create_children_sync(&rights_masks, INF);
    assert!(create_sync_result.is_err());
}

#[cfg_attr(test, test)]
pub(crate) fn buffer_collection_token_group_close_before_all_children_present_fails() {
    let _serial = serial_test_lock();

    let parent = create_initial_token_v1();
    let group = create_group_under_token_v1(&parent);
    // Keep `_child1` alive so the failure observed on `parent` comes from `Close` before
    // `AllChildrenPresent` rather than closing `_child1`.
    let _child1 = create_token_under_group_v1(&group, SAME_RIGHTS_U32);

    // sending Close before AllChildrenPresent expected to cause buffer collection failure
    // one-way message; no visible error yet
    group.close().expect("group Close one-way send");

    // We shouldn't have to wait anywhere near this long, but to avoid flakes we
    // won't fail the test until it's very clear that sysmem hasn't failed the
    // buffer collection despite Close before AllChildrenPresent.
    const WAIT_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);
    let start_wait = zx::MonotonicInstant::get();
    loop {
        // give up after WAIT_DURATION
        assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
        if parent.sync(INF).is_ok() {
            // failure due to Close before AllChildrenPresent takes effect async; try again
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
        } else {
            // expected failure seen - pass
            break;
        }
    }
}

#[cfg(not(test))]
pub(crate) const BOOTFS_TESTS: &[sysmem_test_common::BootfsTest] = sysmem_test_common::bootfs_tests![
    group_prefers_first_child_v1,
    group_close_before_children_set_constraints,
    group_priority_v1,
    group_mini_stress_v1,
    skip_unreachable_child_selections_v1,
    group_child_selection_combination_count_limit_v1,
    group_create_children_sync_v1,
    set_verbose_logging_v1,
    pixel_format_do_not_care_success_v1,
    pixel_format_do_not_care_multiple_pixel_formats_fails_v1,
    pixel_format_do_not_care_unconstrained_fails_v1,
    color_space_do_not_care_success_v1,
    pixel_format_do_not_care_one_color_space_else_fails_v1,
    color_space_do_not_care_unconstrained_color_space_removes_pixel_format_v1,
    duplicate_sync_rights_attenuation_mask_zero_fails,
    buffer_collection_token_group_create_child_zero_attenuation_mask_fails,
    buffer_collection_token_group_create_children_zero_attenuation_mask_fails,
    buffer_collection_token_group_close_before_all_children_present_fails,
];
