// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::helpers::{
    CollectionV2, GroupV2, INF, TokenV2, check_group_alive_v2, check_token_alive_v2,
    connect_to_sysmem_service_v2, convert_token_to_collection_v2,
    create_children_sync_raw_masks_v2, create_group_under_token_v2, create_initial_token_v2,
    create_token_under_group_v2, create_token_under_token_v2, make_min_camping_constraints_v2,
    make_single_participant_collection_v2, set_empty_constraints_v2,
    set_min_camping_constraints_v2, set_picky_constraints_v2,
};
use fidl::endpoints::{ClientEnd, SynchronousProxy as _, create_endpoints};
use fidl_fuchsia_images2 as fimages2;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_component::client::connect_to_protocol_sync;
use rand::rngs::StdRng;
use rand::{RngExt as _, SeedableRng as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use sysmem_test_common::{get_related_koid, nanosleep_duration, serial_test_lock};

enum NodeItem {
    Token(TokenV2),
    Collection(CollectionV2),
    Group(GroupV2),
}

fn assert_wait_failed_with_error_or_peer_closed(
    result: &Result<fsysmem2::BufferCollectionWaitForAllBuffersAllocatedResult, fidl::Error>,
    expected_error: fsysmem2::Error,
) {
    match result {
        Ok(Ok(_)) => panic!("expected WaitForAllBuffersAllocated to fail"),
        Ok(Err(err)) => assert_eq!(*err, expected_error),
        Err(fidl::Error::ClientChannelClosed { epitaph, .. }) => {
            assert!(epitaph.is_peer_closed(), "unexpected epitaph: {epitaph:?}");
        }
        Err(err) => panic!("unexpected FIDL error: {err:?}"),
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_prefers_first_child_v2() {
    let _serial = serial_test_lock();

    let first_child_size = zx::system_get_page_size() as u64 * 16;
    let second_child_size = zx::system_get_page_size() as u64 * 32;

    let root_token = create_initial_token_v2();
    let group = create_group_under_token_v2(&root_token);
    let child_0_token = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
    let child_1_token = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);

    let root = convert_token_to_collection_v2(root_token);
    let child_0 = convert_token_to_collection_v2(child_0_token);
    let child_1 = convert_token_to_collection_v2(child_1_token);
    set_empty_constraints_v2(&root);
    set_picky_constraints_v2(&child_0, first_child_size);
    set_picky_constraints_v2(&child_1, second_child_size);

    group.all_children_present().expect("AllChildrenPresent");

    let wait_result1 = root
        .wait_for_all_buffers_allocated(INF)
        .expect("root WaitForAllBuffersAllocated FIDL")
        .expect("root WaitForAllBuffersAllocated domain");
    let info = wait_result1.buffer_collection_info.unwrap();
    assert_eq!(info.settings.unwrap().buffer_settings.unwrap().size_bytes, Some(first_child_size));

    let wait_result2 = child_0
        .wait_for_all_buffers_allocated(INF)
        .expect("child_0 WaitForAllBuffersAllocated FIDL")
        .expect("child_0 WaitForAllBuffersAllocated domain");
    let info = wait_result2.buffer_collection_info.unwrap();
    assert_eq!(info.settings.unwrap().buffer_settings.unwrap().size_bytes, Some(first_child_size));

    let wait_result3 = child_1.wait_for_all_buffers_allocated(INF);
    // Most clients calling this way won't get the epitaph; this test doesn't either.
    assert_wait_failed_with_error_or_peer_closed(
        &wait_result3,
        fsysmem2::Error::ConstraintsIntersectionEmpty,
    );
}

#[cfg_attr(test, test)]
pub(crate) fn group_priority_v2() {
    let _serial = serial_test_lock();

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

        struct Node {
            parent: Option<usize>,
            children: Vec<usize>,
            // For a group, true means this group's direct child tokens all have is_camper true, and
            // false means the second (ordinal 1) child has is_camper false.
            //
            // For a token, true means this token will specify min_buffer_count_for_camping 1, and
            // false means this token will specify min_buffer_count_for_camping 0.
            is_camper: bool,
            item: Option<NodeItem>,
            picked_group_dfs_preorder_ordinal: u32,
        }

        impl Node {
            fn is_group(&self) -> bool {
                matches!(self.item, Some(NodeItem::Group(_)))
            }
        }

        struct PriorityTree {
            all_nodes: Vec<Node>,
            has_groups: bool,
            un_picked_group_indices: Vec<usize>,
            pre_groups_non_group_indices: Vec<usize>,
            constraints_count: u32,
        }

        impl PriorityTree {
            fn create_node(&mut self, parent: Option<usize>, item: NodeItem) -> usize {
                let node_idx = self.all_nodes.len();
                let is_group = matches!(item, NodeItem::Group(_));
                let mut is_parent_a_group = false;
                let mut parent_child_count = 0;
                if let Some(parent_idx) = parent {
                    self.all_nodes[parent_idx].children.push(node_idx);
                    is_parent_a_group = self.all_nodes[parent_idx].is_group();
                    parent_child_count = self.all_nodes[parent_idx].children.len();
                }
                self.all_nodes.push(Node {
                    parent,
                    children: Vec::new(),
                    is_camper: true,
                    item: Some(item),
                    picked_group_dfs_preorder_ordinal: 0,
                });
                if is_group {
                    self.has_groups = true;
                    self.un_picked_group_indices.push(node_idx);
                } else {
                    // This condition works for tallying constraints count only because we don't
                    // have nested groups in this test.
                    if !is_parent_a_group || parent_child_count == 1 {
                        self.constraints_count += 1;
                    }
                }
                if !self.has_groups && !is_group {
                    self.pre_groups_non_group_indices.push(node_idx);
                }
                node_idx
            }
        }

        let mut tree = PriorityTree {
            all_nodes: Vec::new(),
            has_groups: false,
            un_picked_group_indices: Vec::new(),
            pre_groups_non_group_indices: Vec::new(),
            constraints_count: 0,
        };

        let root_idx = tree.create_node(None, NodeItem::Token(create_initial_token_v2()));

        // This has a bias toward having more nodes directly under nodes that existed for longer,
        // but that's fine.
        for _ in 0..NON_GROUP_COUNT {
            let parent_idx = (prng.random::<u32>() as usize) % tree.all_nodes.len();
            let child_token = match tree.all_nodes[parent_idx].item.as_ref().unwrap() {
                NodeItem::Token(parent_token) => create_token_under_token_v2(parent_token),
                _ => unreachable!("expected token parent"),
            };
            tree.create_node(Some(parent_idx), NodeItem::Token(child_token));
        }
        for _ in 0..GROUP_COUNT {
            let parent_idx = tree.pre_groups_non_group_indices
                [(prng.random::<u32>() as usize) % tree.pre_groups_non_group_indices.len()];
            let group = match tree.all_nodes[parent_idx].item.as_ref().unwrap() {
                NodeItem::Token(parent_token) => create_group_under_token_v2(parent_token),
                _ => unreachable!("expected token parent"),
            };
            let group_idx = tree.create_node(Some(parent_idx), NodeItem::Group(group));
            // A group must have at least one child so go ahead and add that child when we add the
            // group.
            let child_token = match tree.all_nodes[group_idx].item.as_ref().unwrap() {
                NodeItem::Group(group) => {
                    create_token_under_group_v2(group, zx::Rights::SAME_RIGHTS)
                }
                _ => unreachable!("expected group parent"),
            };
            tree.create_node(Some(group_idx), NodeItem::Token(child_token));
        }

        // Pick groups that will have a non-camping ordinal 1 child.
        for _ in 0..PICK_COUNT {
            let which = (prng.random::<u32>() as usize) % tree.un_picked_group_indices.len();
            let group_idx = tree.un_picked_group_indices.remove(which);
            tree.all_nodes[group_idx].is_camper = false;
            let child_token = match tree.all_nodes[group_idx].item.as_ref().unwrap() {
                NodeItem::Group(group) => {
                    create_token_under_group_v2(group, zx::Rights::SAME_RIGHTS)
                }
                _ => unreachable!("expected group node"),
            };
            let token_idx = tree.create_node(Some(group_idx), NodeItem::Token(child_token));
            tree.all_nodes[token_idx].is_camper = false;
        }

        // Set picked group DFS pre-order ordinals.
        {
            struct StackLevel {
                node_idx: usize,
                next_child: usize,
            }
            let mut ordinal: u32 = 0;
            let mut stack = vec![StackLevel { node_idx: root_idx, next_child: 0 }];
            while let Some(cur) = stack.last_mut() {
                let cur_idx = cur.node_idx;
                if cur.next_child == 0 {
                    // visit
                    if tree.all_nodes[cur_idx].is_group() && !tree.all_nodes[cur_idx].is_camper {
                        tree.all_nodes[cur_idx].picked_group_dfs_preorder_ordinal = ordinal;
                        ordinal += 1;
                    }
                }
                if cur.next_child == tree.all_nodes[cur_idx].children.len() {
                    stack.pop();
                    continue;
                }
                let child_idx = tree.all_nodes[cur_idx].children[cur.next_child];
                cur.next_child += 1;
                stack.push(StackLevel { node_idx: child_idx, next_child: 0 });
            }
        }

        // Finalize nodes.
        let max_buffer_count = tree.constraints_count - 1;
        for (idx, node) in tree.all_nodes.iter_mut().enumerate() {
            match node.item.take().unwrap() {
                NodeItem::Group(group) => {
                    group.all_children_present().expect("AllChildrenPresent");
                    node.item = Some(NodeItem::Group(group));
                }
                NodeItem::Token(token) => {
                    let collection = convert_token_to_collection_v2(token);
                    let camping = u32::from(node.is_camper);
                    if idx == root_idx {
                        set_min_camping_constraints_v2(&collection, camping, max_buffer_count);
                    } else {
                        set_min_camping_constraints_v2(&collection, camping, 0);
                    }
                    node.item = Some(NodeItem::Collection(collection));
                }
                NodeItem::Collection(_) => unreachable!("unexpected collection in finalize"),
            }
        }

        // Check nodes.
        for node in &tree.all_nodes {
            let collection = match node.item.as_ref().unwrap() {
                NodeItem::Group(_) => continue,
                NodeItem::Collection(collection) => collection,
                NodeItem::Token(_) => unreachable!("unexpected token in check"),
            };
            let wait_result = collection.wait_for_all_buffers_allocated(INF);
            if !matches!(wait_result, Ok(Ok(_))) {
                let group =
                    &tree.all_nodes[node.parent.expect("failed non-group node must have parent")];
                assert!(!group.is_camper);
                // Only the picked group enumerated last among the picked groups (in DFS pre-order)
                // gives up on camping on a buffer by failing its camping child 0 and using its
                // non-camping child 1 instead. The picked groups with higher priority (more
                // important) instead keep their camping child 0 and fail their non-camping child 1.
                assert_eq!(
                    group.picked_group_dfs_preorder_ordinal < PICK_COUNT - 1,
                    !node.is_camper
                );
            }
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_mini_stress_v2() {
    let _serial = serial_test_lock();

    // In addition to some degree of stress, this tests whether sysmem can find the group child
    // selections that work, given various arrangements of tokens, groups, and constraints
    // compatibility / incompatibility.
    const ITERATIONS: u32 = 50;
    for _ in 0..ITERATIONS {
        let compatible_size = zx::system_get_page_size() as u64;
        let incompatible_size = 2 * zx::system_get_page_size() as u64;
        // We can't go too high here, since we allow groups, and all the groups could end up as
        // sibling groups whose child selections don't hide any of the other groups, leading to a
        // high number of group child selection combinations.
        //
        // Child 0 of a group doesn't count as a "random" child since every group must have at least
        // one child.
        const RANDOM_CHILDREN_COUNT: u32 = 6;

        let seed: u64 = rand::random();
        let mut prng = StdRng::seed_from_u64(seed);

        struct Node {
            parent: Option<usize>,
            children: Vec<usize>,
            is_compatible: bool,
            item: Option<NodeItem>,
            which_child: Option<usize>,
        }

        impl Node {
            fn is_group(&self) -> bool {
                matches!(self.item, Some(NodeItem::Group(_)))
            }
        }

        fn create_node(all_nodes: &mut Vec<Node>, parent: Option<usize>, item: NodeItem) -> usize {
            let node_idx = all_nodes.len();
            if let Some(parent_idx) = parent {
                all_nodes[parent_idx].children.push(node_idx);
            }
            all_nodes.push(Node {
                parent,
                children: Vec::new(),
                is_compatible: false,
                item: Some(item),
                which_child: None,
            });
            node_idx
        }

        fn is_visible(nodes: &[Node], start_idx: usize) -> bool {
            let mut cur = start_idx;
            loop {
                let Some(parent_idx) = nodes[cur].parent else {
                    return true;
                };
                let parent = &nodes[parent_idx];
                if parent.is_group() {
                    let which = parent.which_child.expect("group which_child must be set");
                    if parent.children[which] != cur {
                        return false;
                    }
                }
                cur = parent_idx;
            }
        }

        let mut all_nodes: Vec<Node> = Vec::new();
        create_node(&mut all_nodes, None, NodeItem::Token(create_initial_token_v2()));

        // This has a bias toward having more nodes directly under nodes that existed for longer,
        // but that's fine.
        for _ in 0..RANDOM_CHILDREN_COUNT {
            let parent_idx = (prng.random::<u32>() as usize) % all_nodes.len();
            if all_nodes[parent_idx].is_group() {
                let child_token = match all_nodes[parent_idx].item.as_ref().unwrap() {
                    NodeItem::Group(group) => {
                        create_token_under_group_v2(group, zx::Rights::SAME_RIGHTS)
                    }
                    _ => unreachable!("expected group parent"),
                };
                create_node(&mut all_nodes, Some(parent_idx), NodeItem::Token(child_token));
            } else if prng.random::<u32>() % 2 == 0 {
                let child_token = match all_nodes[parent_idx].item.as_ref().unwrap() {
                    NodeItem::Token(token) => create_token_under_token_v2(token),
                    _ => unreachable!("expected token parent"),
                };
                create_node(&mut all_nodes, Some(parent_idx), NodeItem::Token(child_token));
            } else {
                let group = match all_nodes[parent_idx].item.as_ref().unwrap() {
                    NodeItem::Token(token) => create_group_under_token_v2(token),
                    _ => unreachable!("expected token parent"),
                };
                let group_idx =
                    create_node(&mut all_nodes, Some(parent_idx), NodeItem::Group(group));
                // A group must have at least one child so go ahead and add that child when we add
                // the group.
                let child_token = match all_nodes[group_idx].item.as_ref().unwrap() {
                    NodeItem::Group(group) => {
                        create_token_under_group_v2(group, zx::Rights::SAME_RIGHTS)
                    }
                    _ => unreachable!("expected group parent"),
                };
                create_node(&mut all_nodes, Some(group_idx), NodeItem::Token(child_token));
            }
        }

        // Select group children.
        for node in &mut all_nodes {
            if !node.is_group() {
                continue;
            }
            node.which_child = Some((prng.random::<u32>() as usize) % node.children.len());
        }

        // Find visible nodes and mark compatible.
        for idx in 0..all_nodes.len() {
            if !is_visible(&all_nodes, idx) {
                continue;
            }
            if all_nodes[idx].is_group() {
                continue;
            }
            all_nodes[idx].is_compatible = true;
        }

        // Finalize nodes concurrently across threads.
        {
            let ready_threads = AtomicUsize::new(0);
            let threads_go = AtomicBool::new(false);
            let total_threads = all_nodes.len();
            std::thread::scope(|s| {
                let ready_threads = &ready_threads;
                let threads_go = &threads_go;
                for node in &mut all_nodes {
                    s.spawn(move || {
                        ready_threads.fetch_add(1, Ordering::SeqCst);
                        while !threads_go.load(Ordering::SeqCst) {
                            std::thread::yield_now();
                        }
                        match node.item.take().unwrap() {
                            NodeItem::Group(group) => {
                                group.all_children_present().expect("AllChildrenPresent");
                                node.item = Some(NodeItem::Group(group));
                            }
                            NodeItem::Token(token) => {
                                let collection = convert_token_to_collection_v2(token);
                                let size = if node.is_compatible {
                                    compatible_size
                                } else {
                                    incompatible_size
                                };
                                set_picky_constraints_v2(&collection, size);
                                node.item = Some(NodeItem::Collection(collection));
                            }
                            NodeItem::Collection(_) => {
                                unreachable!("unexpected collection in finalize")
                            }
                        }
                    });
                }
                while ready_threads.load(Ordering::SeqCst) != total_threads {
                    std::thread::yield_now();
                }
                threads_go.store(true, Ordering::SeqCst);
            });
        }

        // Check nodes.
        for node in &all_nodes {
            let collection = match node.item.as_ref().unwrap() {
                NodeItem::Group(_) => continue,
                NodeItem::Collection(collection) => collection,
                NodeItem::Token(_) => unreachable!("unexpected token in check"),
            };
            let wait_result = collection.wait_for_all_buffers_allocated(INF);
            if !node.is_compatible {
                assert_wait_failed_with_error_or_peer_closed(
                    &wait_result,
                    fsysmem2::Error::ConstraintsIntersectionEmpty,
                );
                continue;
            }
            let response =
                wait_result.expect("compatible wait FIDL").expect("compatible wait domain");
            assert_eq!(
                response
                    .buffer_collection_info
                    .unwrap()
                    .settings
                    .unwrap()
                    .buffer_settings
                    .unwrap()
                    .size_bytes,
                Some(compatible_size)
            );
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn skip_unreachable_child_selections_v2() {
    let _serial = serial_test_lock();

    let compatible_size = zx::system_get_page_size() as u64;
    let incompatible_size = 2 * zx::system_get_page_size() as u64;
    let mut incompatible_tokens: Vec<TokenV2> = Vec::new();
    let mut compatible_tokens: Vec<TokenV2> = Vec::new();
    let mut groups: Vec<GroupV2> = Vec::new();
    let mut collections: Vec<CollectionV2> = Vec::new();

    compatible_tokens.push(create_initial_token_v2());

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
    for i in 0..63 {
        let group = {
            let cur_token =
                if i == 0 { &compatible_tokens[0] } else { incompatible_tokens.last().unwrap() };
            create_group_under_token_v2(cur_token)
        };
        // We create the next_token first, because we want to prefer the deeper sub-tree.
        let next_token = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
        incompatible_tokens.push(next_token);
        let shorter_child = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
        compatible_tokens.push(shorter_child);
        groups.push(group);
    }

    for token in compatible_tokens {
        let collection = convert_token_to_collection_v2(token);
        set_picky_constraints_v2(&collection, compatible_size);
        collections.push(collection);
    }
    for token in incompatible_tokens {
        let collection = convert_token_to_collection_v2(token);
        set_picky_constraints_v2(&collection, incompatible_size);
        collections.push(collection);
    }
    for group in &groups {
        group.all_children_present().expect("AllChildrenPresent");
    }

    // Only two collections will succeed - the root and the right child of the group directly under
    // the root.
    let failed_collections = collections.split_off(2);
    let success_collections = collections;

    for collection in &success_collections {
        let wait_result = collection
            .wait_for_all_buffers_allocated(INF)
            .expect("success wait FIDL")
            .expect("success wait domain");
        let info = wait_result.buffer_collection_info.unwrap();
        assert_eq!(
            info.settings.unwrap().buffer_settings.unwrap().size_bytes,
            Some(compatible_size)
        );
    }

    for collection in &failed_collections {
        let wait_result = collection.wait_for_all_buffers_allocated(INF);
        assert_wait_failed_with_error_or_peer_closed(
            &wait_result,
            fsysmem2::Error::ConstraintsIntersectionEmpty,
        );
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_child_selection_combination_count_limit_v2() {
    let _serial = serial_test_lock();

    let compatible_size = zx::system_get_page_size() as u64;
    let incompatible_size = 2 * zx::system_get_page_size() as u64;
    let mut incompatible_tokens: Vec<TokenV2> = Vec::new();
    let mut compatible_tokens: Vec<TokenV2> = Vec::new();
    let mut groups: Vec<GroupV2> = Vec::new();
    let mut collections: Vec<CollectionV2> = Vec::new();

    let root_token = create_initial_token_v2();
    // Essentially counting to 2^64 would take too long and cause the test to time out. The fact
    // that the test doesn't time out (and instead the logical allocation fails) shows that sysmem
    // isn't trying all the group child selections, by design.
    for _ in 0..64 {
        let group = create_group_under_token_v2(&root_token);
        let child_token_0 = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
        compatible_tokens.push(child_token_0);
        let child_token_1 = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
        compatible_tokens.push(child_token_1);
        groups.push(group);
    }
    incompatible_tokens.push(root_token);

    for token in compatible_tokens {
        let collection = convert_token_to_collection_v2(token);
        set_picky_constraints_v2(&collection, compatible_size);
        collections.push(collection);
    }
    for token in incompatible_tokens {
        let collection = convert_token_to_collection_v2(token);
        set_picky_constraints_v2(&collection, incompatible_size);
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
        let wait_result = collection.wait_for_all_buffers_allocated(INF);
        assert_wait_failed_with_error_or_peer_closed(
            &wait_result,
            fsysmem2::Error::TooManyGroupChildCombinations,
        );
    }
}

#[cfg_attr(test, test)]
pub(crate) fn group_create_children_sync_v2() {
    let _serial = serial_test_lock();

    for is_oddball_writable in [false, true] {
        let compatible_size = zx::system_get_page_size() as u64;
        let incompatible_size = 2 * zx::system_get_page_size() as u64;
        let root_token = create_initial_token_v2();
        let group = create_group_under_token_v2(&root_token);
        check_group_alive_v2(&group);

        const TOKEN_COUNT: usize = 16;
        let mut rights_attenuation_masks = vec![zx::Rights::SAME_RIGHTS.bits(); TOKEN_COUNT];
        const ODDBALL_INDEX: usize = TOKEN_COUNT / 2;
        if !is_oddball_writable {
            rights_attenuation_masks[ODDBALL_INDEX] = 0xFFFF_FFFF & !zx::Rights::WRITE.bits();
            assert_eq!(rights_attenuation_masks[ODDBALL_INDEX] & zx::Rights::WRITE.bits(), 0);
        }

        let (group, create_result) =
            create_children_sync_raw_masks_v2(group, rights_attenuation_masks);
        let token_clients = create_result.expect("CreateChildrenSync");
        let mut tokens: Vec<TokenV2> =
            token_clients.into_iter().map(|c| TokenV2::new(c.into_channel())).collect();
        tokens.push(root_token);

        let token_len = tokens.len();
        let is_root = |index: usize| index == token_len - 1;
        let is_oddball = |index: usize| index == ODDBALL_INDEX;
        let is_compatible = |index: usize| is_oddball(index) || is_root(index);

        let collections: Vec<CollectionV2> =
            tokens.into_iter().map(convert_token_to_collection_v2).collect();
        for (index, collection) in collections.iter().enumerate() {
            let size = if is_compatible(index) { compatible_size } else { incompatible_size };
            set_picky_constraints_v2(collection, size);
        }
        group.all_children_present().expect("AllChildrenPresent");

        for (index, collection) in collections.iter().enumerate() {
            let wait_result = collection.wait_for_all_buffers_allocated(INF);
            if !is_compatible(index) {
                assert_wait_failed_with_error_or_peer_closed(
                    &wait_result,
                    fsysmem2::Error::ConstraintsIntersectionEmpty,
                );
                continue;
            }
            let response = wait_result.expect("wait FIDL").expect("wait domain");
            let info = response.buffer_collection_info.unwrap();
            // root and oddball both said min_buffer_count_for_camping 1
            let buffers = info.buffers.as_ref().unwrap();
            assert_eq!(buffers.len(), 2);
            assert_eq!(
                info.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().size_bytes,
                Some(compatible_size)
            );
            let vmo = buffers[0].vmo.as_ref().unwrap();
            let _basic_info = vmo.basic_info().expect("vmo basic_info");
            let data: [u8; 1] = [42];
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
pub(crate) fn set_verbose_logging_v2() {
    let _serial = serial_test_lock();

    // Verbose logging shouldn't have any observable effect via the sysmem protocols, so this test
    // mainly just checks that having verbose logging enabled for a failed allocation doesn't crash
    // sysmem. In addition, the log output during this test can be manually checked to make sure
    // it's significantly more verbose as intended.

    let root_token = create_initial_token_v2();
    root_token.set_verbose_logging().expect("SetVerboseLogging");
    let child_token = create_token_under_token_v2(&root_token);
    let child2_token = create_token_under_token_v2(&child_token);
    check_token_alive_v2(&child_token);
    check_token_alive_v2(&child2_token);

    let compatible_size = zx::system_get_page_size() as u64;
    let incompatible_size = 2 * zx::system_get_page_size() as u64;
    let root = convert_token_to_collection_v2(root_token);
    let child = convert_token_to_collection_v2(child_token);
    let child2 = convert_token_to_collection_v2(child2_token);
    set_picky_constraints_v2(&root, compatible_size);
    set_picky_constraints_v2(&child, incompatible_size);
    set_empty_constraints_v2(&child2);

    let root_result = root.wait_for_all_buffers_allocated(INF);
    assert_wait_failed_with_error_or_peer_closed(
        &root_result,
        fsysmem2::Error::ConstraintsIntersectionEmpty,
    );
    let child_result = child.wait_for_all_buffers_allocated(INF);
    assert_wait_failed_with_error_or_peer_closed(
        &child_result,
        fsysmem2::Error::ConstraintsIntersectionEmpty,
    );
    let child2_result = child2.wait_for_all_buffers_allocated(INF);
    assert_wait_failed_with_error_or_peer_closed(
        &child2_result,
        fsysmem2::Error::ConstraintsIntersectionEmpty,
    );

    // Make sure sysmem is still alive.
    let check_token = create_initial_token_v2();
    check_token.sync(INF).expect("check_token Sync");
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_success_v2() {
    let _serial = serial_test_lock();

    let token1 = create_initial_token_v2();
    let token2 = create_token_under_token_v2(&token1);

    let collection1 = convert_token_to_collection_v2(token1);
    let collection2 = convert_token_to_collection_v2(token2);

    let mut c2 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        buffer_memory_constraints: Some(fsysmem2::BufferMemoryConstraints {
            min_size_bytes: Some(1),
            max_size_bytes: Some(512 * 1024 * 1024),
            ..Default::default()
        }),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
            min_size: Some(fmath::SizeU { width: 32, height: 32 }),
            ..Default::default()
        }]),
        ..Default::default()
    };

    // clone / copy
    let mut c1 = c2.clone();

    c1.image_format_constraints.as_mut().unwrap()[0].pixel_format =
        Some(fimages2::PixelFormat::DoNotCare);
    c2.image_format_constraints.as_mut().unwrap()[0].pixel_format =
        Some(fimages2::PixelFormat::Nv12);

    assert!(c1.image_format_constraints.as_ref().unwrap()[0].pixel_format_modifier.is_none());
    assert!(c2.image_format_constraints.as_ref().unwrap()[0].pixel_format_modifier.is_none());

    collection1.set_verbose_logging().expect("SetVerboseLogging");

    collection1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(c1),
            ..Default::default()
        })
        .expect("collection1 SetConstraints");

    collection2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(c2),
            ..Default::default()
        })
        .expect("collection2 SetConstraints");

    let wait_result1 = collection1
        .wait_for_all_buffers_allocated(INF)
        .expect("wait_result1 FIDL")
        .expect("wait_result1 domain");
    let _wait_result2 = collection2
        .wait_for_all_buffers_allocated(INF)
        .expect("wait_result2 FIDL")
        .expect("wait_result2 domain");

    let info1 = wait_result1.buffer_collection_info.unwrap();
    assert_eq!(info1.buffers.unwrap().len(), 2);
    assert_eq!(
        info1.settings.unwrap().image_format_constraints.unwrap().pixel_format,
        Some(fimages2::PixelFormat::Nv12)
    );
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_multiple_pixel_formats_fails_v2() {
    let _serial = serial_test_lock();

    // pass 0 - verify success when single pixel format
    // pass 1 - verify failure when multiple pixel formats
    // pass 2 - verify failure when multiple pixel formats (Invalid variant)
    for pass in 0..3u32 {
        let token1 = create_initial_token_v2();
        let token2 = create_token_under_token_v2(&token1);

        let collection1 = convert_token_to_collection_v2(token1);
        let collection2 = convert_token_to_collection_v2(token2);

        let mut c2 = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
                min_size: Some(fmath::SizeU { width: 32, height: 32 }),
                ..Default::default()
            }]),
            ..Default::default()
        };

        // clone / copy
        let mut c1 = c2.clone();

        // Setting two pixel_format values will intentionally cause failure.
        let c1_ifcs = c1.image_format_constraints.as_mut().unwrap();
        c1_ifcs[0].pixel_format = Some(fimages2::PixelFormat::DoNotCare);
        if pass != 0 {
            let mut second = c1_ifcs[0].clone();
            second.pixel_format = match pass {
                1 => Some(fimages2::PixelFormat::Nv12),
                2 => Some(fimages2::PixelFormat::Invalid),
                _ => unreachable!(),
            };
            c1_ifcs.push(second);
        }

        c2.image_format_constraints.as_mut().unwrap()[0].pixel_format =
            Some(fimages2::PixelFormat::Nv12);

        collection2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(c2),
                ..Default::default()
            })
            .expect("collection2 SetConstraints");

        collection1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(c1),
                ..Default::default()
            })
            .expect("collection1 SetConstraints");

        let wait_result1 = collection1.wait_for_all_buffers_allocated(INF);
        let wait_result2 = collection2.wait_for_all_buffers_allocated(INF);

        if pass == 0 {
            let info1 = wait_result1
                .expect("wait_result1 FIDL")
                .expect("wait_result1 domain")
                .buffer_collection_info
                .unwrap();
            let _info2 = wait_result2.expect("wait_result2 FIDL").expect("wait_result2 domain");
            assert_eq!(
                info1.settings.unwrap().image_format_constraints.unwrap().pixel_format,
                Some(fimages2::PixelFormat::Nv12)
            );
        } else {
            assert!(!matches!(wait_result1, Ok(Ok(_))));
            assert!(!matches!(wait_result2, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_unconstrained_fails_v2() {
    let _serial = serial_test_lock();

    // pass 0 - verify success when not all participants are unconstrained pixel format
    // pass 1 - verify failure when all participants are unconstrained pixel format
    for pass in 0..2u32 {
        let token1 = create_initial_token_v2();
        let token2 = create_token_under_token_v2(&token1);

        let collection1 = convert_token_to_collection_v2(token1);
        let collection2 = convert_token_to_collection_v2(token2);

        let mut c2 = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                color_spaces: Some(vec![fimages2::ColorSpace::Rec709]),
                min_size: Some(fmath::SizeU { width: 32, height: 32 }),
                ..Default::default()
            }]),
            ..Default::default()
        };

        // clone / copy
        let mut c1 = c2.clone();

        c1.image_format_constraints.as_mut().unwrap()[0].pixel_format =
            Some(fimages2::PixelFormat::DoNotCare);

        c2.image_format_constraints.as_mut().unwrap()[0].pixel_format = match pass {
            0 => Some(fimages2::PixelFormat::Nv12),
            1 => {
                // Not constraining the pixel format overall will intentionally cause failure.
                Some(fimages2::PixelFormat::DoNotCare)
            }
            _ => unreachable!(),
        };

        collection1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(c1),
                ..Default::default()
            })
            .expect("collection1 SetConstraints");

        collection2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(c2),
                ..Default::default()
            })
            .expect("collection2 SetConstraints");

        let wait_result1 = collection1.wait_for_all_buffers_allocated(INF);
        let wait_result2 = collection2.wait_for_all_buffers_allocated(INF);

        if pass == 0 {
            let info1 = wait_result1
                .expect("wait_result1 FIDL")
                .expect("wait_result1 domain")
                .buffer_collection_info
                .unwrap();
            let _info2 = wait_result2.expect("wait_result2 FIDL").expect("wait_result2 domain");
            assert_eq!(
                info1.settings.unwrap().image_format_constraints.unwrap().pixel_format,
                Some(fimages2::PixelFormat::Nv12)
            );
        } else {
            assert!(!matches!(wait_result1, Ok(Ok(_))));
            assert!(!matches!(wait_result2, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn color_space_do_not_care_success_v2() {
    let _serial = serial_test_lock();

    let token1 = create_initial_token_v2();
    let token2 = create_token_under_token_v2(&token1);

    let collection1 = convert_token_to_collection_v2(token1);
    let collection2 = convert_token_to_collection_v2(token2);

    let mut c2 = fsysmem2::BufferCollectionConstraints {
        usage: Some(fsysmem2::BufferUsage {
            cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
            ..Default::default()
        }),
        min_buffer_count_for_camping: Some(1),
        image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
            pixel_format: Some(fimages2::PixelFormat::Nv12),
            min_size: Some(fmath::SizeU { width: 32, height: 32 }),
            ..Default::default()
        }]),
        ..Default::default()
    };

    // clone / copy
    let mut c1 = c2.clone();

    c1.image_format_constraints.as_mut().unwrap()[0].color_spaces =
        Some(vec![fimages2::ColorSpace::DoNotCare]);
    c2.image_format_constraints.as_mut().unwrap()[0].color_spaces =
        Some(vec![fimages2::ColorSpace::Rec709]);

    collection1
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(c1),
            ..Default::default()
        })
        .expect("collection1 SetConstraints");

    collection2
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(c2),
            ..Default::default()
        })
        .expect("collection2 SetConstraints");

    let wait_result1 = collection1
        .wait_for_all_buffers_allocated(INF)
        .expect("wait_result1 FIDL")
        .expect("wait_result1 domain");
    let _wait_result2 = collection2
        .wait_for_all_buffers_allocated(INF)
        .expect("wait_result2 FIDL")
        .expect("wait_result2 domain");

    let info1 = wait_result1.buffer_collection_info.unwrap();
    assert_eq!(info1.buffers.unwrap().len(), 2);
    let ifc = info1.settings.unwrap().image_format_constraints.unwrap();
    assert_eq!(ifc.pixel_format, Some(fimages2::PixelFormat::Nv12));
    assert_eq!(ifc.color_spaces.unwrap()[0], fimages2::ColorSpace::Rec709);
}

#[cfg_attr(test, test)]
pub(crate) fn pixel_format_do_not_care_one_color_space_else_fails_v2() {
    let _serial = serial_test_lock();

    // In pass 0, c1 sets ColorSpace::DoNotCare as the single color space - in this pass we expect
    // success.
    //
    // In pass 1, c1 sets ColorSpace::DoNotCare alongside another color space (> 1 color space) -
    // in this pass we expect failure.
    //
    // Pass 2 is a variant of pass 1 that sets the other color space to ColorSpace::Invalid
    // instead.
    for pass in 0..3u32 {
        let token1 = create_initial_token_v2();
        let token2 = create_token_under_token_v2(&token1);

        let collection1 = convert_token_to_collection_v2(token1);
        let collection2 = convert_token_to_collection_v2(token2);

        let mut c2 = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::Nv12),
                min_size: Some(fmath::SizeU { width: 32, height: 32 }),
                ..Default::default()
            }]),
            ..Default::default()
        };

        // clone / copy
        let mut c1 = c2.clone();

        // Setting >= 2 color spaces where at least one is ColorSpace::DoNotCare will trigger
        // failure, regardless of what the specific additional color space(s) are.
        c1.image_format_constraints.as_mut().unwrap()[0].color_spaces = Some(match pass {
            0 => vec![fimages2::ColorSpace::DoNotCare],
            1 => vec![fimages2::ColorSpace::DoNotCare, fimages2::ColorSpace::Rec709],
            2 => vec![fimages2::ColorSpace::Invalid, fimages2::ColorSpace::DoNotCare],
            _ => unreachable!(),
        });

        c2.image_format_constraints.as_mut().unwrap()[0].color_spaces =
            Some(vec![fimages2::ColorSpace::Rec709]);

        collection1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(c1),
                ..Default::default()
            })
            .expect("collection1 SetConstraints");

        collection2
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(c2),
                ..Default::default()
            })
            .expect("collection2 SetConstraints");

        let wait_result1 = collection1.wait_for_all_buffers_allocated(INF);
        let wait_result2 = collection2.wait_for_all_buffers_allocated(INF);

        if pass == 0 {
            let info1 = wait_result1
                .expect("wait_result1 FIDL")
                .expect("wait_result1 domain")
                .buffer_collection_info
                .unwrap();
            let _info2 = wait_result2.expect("wait_result2 FIDL").expect("wait_result2 domain");
            assert_eq!(
                info1.settings.unwrap().image_format_constraints.unwrap().color_spaces.unwrap()[0],
                fimages2::ColorSpace::Rec709
            );
        } else {
            assert!(!matches!(wait_result1, Ok(Ok(_))));
            assert!(!matches!(wait_result2, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn color_space_do_not_care_unconstrained_color_space_removes_pixel_format_v2() {
    let _serial = serial_test_lock();

    // In pass 0, we verify that with a participant (2) that does constrain the color space,
    // allocation succeeds.
    //
    // In pass 1, we verify that essentially "removing" the constraining participant (2) is enough
    // to cause a failure, despite participant 1 setting the same constraints it did in pass 0
    // (setting ColorSpace::DoNotCare).
    //
    // This way, we know that the reason for the failure seen by participant 1 in pass 1 is the
    // lack of any participant that constrains the color space, not just a problem with constraints
    // set by participant 1 (in both passes).
    for pass in 0..2u32 {
        let token1 = create_initial_token_v2();
        let token2 = if pass == 0 { Some(create_token_under_token_v2(&token1)) } else { None };

        let collection1 = convert_token_to_collection_v2(token1);
        let collection2 = token2.map(convert_token_to_collection_v2);

        let mut c1 = fsysmem2::BufferCollectionConstraints {
            usage: Some(fsysmem2::BufferUsage {
                cpu: Some(fsysmem2::CPU_USAGE_WRITE_OFTEN),
                ..Default::default()
            }),
            min_buffer_count_for_camping: Some(1),
            image_format_constraints: Some(vec![fsysmem2::ImageFormatConstraints {
                pixel_format: Some(fimages2::PixelFormat::Nv12),
                min_size: Some(fmath::SizeU { width: 32, height: 32 }),
                ..Default::default()
            }]),
            ..Default::default()
        };

        // clone / copy
        let mut c2 = c1.clone();
        c1.image_format_constraints.as_mut().unwrap()[0].color_spaces =
            Some(vec![fimages2::ColorSpace::DoNotCare]);
        if pass == 0 {
            // c2 constrains the color space by setting a valid specific value.
            c2.image_format_constraints.as_mut().unwrap()[0].color_spaces =
                Some(vec![fimages2::ColorSpace::Rec709]);
        }

        collection1
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(c1),
                ..Default::default()
            })
            .expect("collection1 SetConstraints");
        if let Some(ref c2_collection) = collection2 {
            c2_collection
                .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                    constraints: Some(c2),
                    ..Default::default()
                })
                .expect("collection2 SetConstraints");
        }

        let wait_result1 = collection1.wait_for_all_buffers_allocated(INF);
        if pass == 0 {
            // Expected success because c2's constraining of the color space allows for c1's lack
            // of constraining of the color space.
            let info1 = wait_result1
                .expect("wait_result1 FIDL")
                .expect("wait_result1 domain")
                .buffer_collection_info
                .unwrap();
            let _wait_result2 = collection2
                .as_ref()
                .unwrap()
                .wait_for_all_buffers_allocated(INF)
                .expect("wait_result2 FIDL")
                .expect("wait_result2 domain");
            // May as well check that the color space is indeed Rec709, though this is also checked
            // by color_space_do_not_care_success_v2 above.
            assert_eq!(
                info1.settings.unwrap().image_format_constraints.unwrap().color_spaces.unwrap()[0],
                fimages2::ColorSpace::Rec709
            );
        } else {
            // Expect failed because c2's constraining of the color space is missing in pass 1,
            // leaving the color space completely unconstrained. By design, sysmem doesn't
            // arbitrarily select a color space when the color space is completely unconstrained
            // (at least for now).
            assert!(!matches!(wait_result1, Ok(Ok(_))));
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn vmo_inspect_right() {
    let _serial = serial_test_lock();

    let collection =
        make_single_participant_collection_v2().expect("make_single_participant_collection_v2");
    set_picky_constraints_v2(&collection, 64 * 1024);
    let wait_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    let buffer_collection_info = wait_result.buffer_collection_info.unwrap();
    let buffers = buffer_collection_info.buffers.unwrap();
    assert_eq!(buffers.len(), 1);
    let vmo = buffers[0].vmo.as_ref().unwrap();
    // ZX_RIGHT_INSPECT right allows basic_info (zx_object_get_info ZX_INFO_HANDLE_BASIC) to work.
    vmo.basic_info().expect("basic_info requires ZX_RIGHT_INSPECT");
}

#[cfg_attr(test, test)]
pub(crate) fn get_buffer_collection_id() {
    let _serial = serial_test_lock();

    let token = create_initial_token_v2();
    let token_buffer_collection_id = token
        .get_buffer_collection_id(INF)
        .expect("token GetBufferCollectionId")
        .buffer_collection_id
        .unwrap();
    assert_ne!(zx::sys::ZX_KOID_INVALID, token_buffer_collection_id, "0?");
    assert_ne!(zx::sys::ZX_KOID_KERNEL, token_buffer_collection_id, "unexpected value");

    let group = create_group_under_token_v2(&token);
    let group_buffer_collection_id = group
        .get_buffer_collection_id(INF)
        .expect("group GetBufferCollectionId")
        .buffer_collection_id
        .unwrap();
    assert_eq!(
        token_buffer_collection_id, group_buffer_collection_id,
        "id via token and group must match"
    );

    let collection = convert_token_to_collection_v2(token);
    let collection_buffer_collection_id = collection
        .get_buffer_collection_id(INF)
        .expect("collection GetBufferCollectionId")
        .buffer_collection_id
        .unwrap();
    assert_eq!(
        token_buffer_collection_id, collection_buffer_collection_id,
        "id via token and collection must match"
    );

    // This nop (empty constraints) child is just to make the group happy, since a zero-child group
    // intentionally fails.
    let nop_child_token = create_token_under_group_v2(&group, zx::Rights::SAME_RIGHTS);
    let nop_child_collection = convert_token_to_collection_v2(nop_child_token);
    set_empty_constraints_v2(&nop_child_collection);
    // This indicates that the group is ready for allocation (similar to SetConstraints for
    // collection).
    group.all_children_present().expect("AllChildrenPresent");

    // Indicate that collection is ready for allocation.
    set_picky_constraints_v2(&collection, zx::system_get_page_size() as u64);

    let wait_result = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    let info = wait_result.buffer_collection_info.unwrap();
    assert_eq!(token_buffer_collection_id, info.buffer_collection_id.unwrap());
}

#[cfg_attr(test, test)]
pub(crate) fn get_vmo_info() {
    let _serial = serial_test_lock();

    let non_matching_single_buffer_settings_vmo = {
        let token = create_initial_token_v2();
        let collection = convert_token_to_collection_v2(token);
        let mut constraints = make_min_camping_constraints_v2(1, 0);
        let bmc = constraints.buffer_memory_constraints.as_mut().unwrap();
        *bmc.min_size_bytes.as_mut().unwrap() *= 2;
        *bmc.max_size_bytes.as_mut().unwrap() *= 2;
        let expected_size = bmc.min_size_bytes.unwrap();
        collection
            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                constraints: Some(constraints),
                ..Default::default()
            })
            .expect("SetConstraints");
        let wait_result = collection
            .wait_for_all_buffers_allocated(INF)
            .expect("WaitForAllBuffersAllocated FIDL")
            .expect("WaitForAllBuffersAllocated domain");
        let info = wait_result.buffer_collection_info.unwrap();
        let buffer_size =
            info.settings.as_ref().unwrap().buffer_settings.as_ref().unwrap().size_bytes.unwrap();
        assert_eq!(buffer_size, expected_size);
        assert_eq!(buffer_size, 2 * zx::system_get_page_size() as u64);
        info.buffers.unwrap().into_iter().next().unwrap().vmo.unwrap()
    };
    assert!(!non_matching_single_buffer_settings_vmo.is_invalid());

    // With this many potential combinations, we don't test every possible combination. Using a
    // generated list of parameter combos seems like another valid option, but we have some
    // dependencies among parameters which would lead to non-trivial and non-local logic somewhere
    // else to build the right combos for this test, and the lack of parameter names when using
    // parameter combo lists isn't great when there are this many params. To a limited degree wrt
    // this context, this test can be thought of as having some similarities to a "model based
    // test"; parameterized test tables would similarly not be a great fit.
    //
    // These are similar to the loop vars of the nested loops below, but these don't have their own
    // loops to avoid 8x iterations.
    let mut is_need_single_buffer_settings_set_to_false = false;
    let mut is_need_weak_set_to_false = false;
    let mut is_vmo_settings_to_check_matching = false;
    let mut is_vmo_settings_to_check_ignore_size = false;

    for is_vmo_settings_to_check_set in [false, true] {
        for is_need_weak in [false, true] {
            for is_need_single_buffer_settings in [false, true] {
                for is_constraints_to_check_set in [false, true] {
                    for is_constraints_ok in [false, true] {
                        const BUFFER_COUNT: usize = 10;
                        let token = create_initial_token_v2();
                        let weak_token = create_token_under_token_v2(&token);
                        weak_token.set_weak().expect("weak_token SetWeak");
                        let buffer_collection_id = token
                            .get_buffer_collection_id(INF)
                            .expect("GetBufferCollectionId")
                            .buffer_collection_id
                            .unwrap();
                        let collection = convert_token_to_collection_v2(token);
                        let weak_collection = convert_token_to_collection_v2(weak_token);

                        let constraints = make_min_camping_constraints_v2(BUFFER_COUNT as u32, 0);
                        collection
                            .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
                                constraints: Some(constraints),
                                ..Default::default()
                            })
                            .expect("collection SetConstraints");

                        set_min_camping_constraints_v2(&weak_collection, 0, 0);

                        let mut collection_info = collection
                            .wait_for_all_buffers_allocated(INF)
                            .expect("collection WaitForAllBuffersAllocated FIDL")
                            .expect("collection WaitForAllBuffersAllocated domain")
                            .buffer_collection_info
                            .unwrap();

                        weak_collection
                            .set_weak_ok(fsysmem2::NodeSetWeakOkRequest::default())
                            .expect("weak_collection SetWeakOk");

                        let weak_collection_info = weak_collection
                            .wait_for_all_buffers_allocated(INF)
                            .expect("weak_collection WaitForAllBuffersAllocated FIDL")
                            .expect("weak_collection WaitForAllBuffersAllocated domain")
                            .buffer_collection_info
                            .unwrap();

                        // Close collection to get rid of the strong VMOs held server-side by
                        // collection, so that we can test closing the last strong VMO below.
                        let _ = collection.release();
                        drop(collection);

                        let sysmem =
                            connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
                        for buffer_index in 0..BUFFER_COUNT {
                            let dup_strong_vmo = collection_info.buffers.as_ref().unwrap()
                                [buffer_index]
                                .vmo
                                .as_ref()
                                .unwrap()
                                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                .expect("duplicate strong vmo");

                            let mut get_vmo_info_request = fsysmem2::AllocatorGetVmoInfoRequest {
                                vmo: Some(dup_strong_vmo),
                                ..Default::default()
                            };

                            if is_constraints_to_check_set {
                                let mut constraints_to_check =
                                    make_min_camping_constraints_v2(0, 0);
                                let bmc = constraints_to_check
                                    .buffer_memory_constraints
                                    .as_mut()
                                    .unwrap();
                                if is_constraints_ok {
                                    assert_eq!(
                                        bmc.min_size_bytes,
                                        Some(zx::system_get_page_size() as u64)
                                    );
                                    assert_eq!(
                                        bmc.max_size_bytes,
                                        Some(zx::system_get_page_size() as u64)
                                    );
                                } else {
                                    *bmc.min_size_bytes.as_mut().unwrap() *= 2;
                                    *bmc.max_size_bytes.as_mut().unwrap() *= 2;
                                }
                                get_vmo_info_request.constraints_to_check =
                                    Some(constraints_to_check);
                            }
                            assert_eq!(
                                get_vmo_info_request.constraints_to_check.is_some(),
                                is_constraints_to_check_set
                            );

                            if is_need_single_buffer_settings {
                                get_vmo_info_request.need_single_buffer_settings = Some(true);
                            } else {
                                if is_need_single_buffer_settings_set_to_false {
                                    get_vmo_info_request.need_single_buffer_settings = Some(false);
                                }
                                is_need_single_buffer_settings_set_to_false =
                                    !is_need_single_buffer_settings_set_to_false;
                            }
                            assert_eq!(
                                get_vmo_info_request.need_single_buffer_settings == Some(true),
                                is_need_single_buffer_settings
                            );

                            if is_need_weak {
                                get_vmo_info_request.need_weak = Some(true);
                            } else {
                                if is_need_weak_set_to_false {
                                    get_vmo_info_request.need_weak = Some(false);
                                }
                                is_need_weak_set_to_false = !is_need_weak_set_to_false;
                            }
                            assert_eq!(get_vmo_info_request.need_weak == Some(true), is_need_weak);

                            if is_vmo_settings_to_check_set {
                                let to_dup = if is_vmo_settings_to_check_matching {
                                    collection_info.buffers.as_ref().unwrap()[1]
                                        .vmo
                                        .as_ref()
                                        .unwrap()
                                } else {
                                    &non_matching_single_buffer_settings_vmo
                                };
                                assert!(!to_dup.is_invalid());
                                let dup = to_dup
                                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                    .expect("duplicate to_dup vmo");
                                get_vmo_info_request.vmo_settings_to_check = Some(dup);
                                if is_vmo_settings_to_check_ignore_size {
                                    get_vmo_info_request.vmo_settings_to_check_ignore_size =
                                        Some(true);
                                }
                            }

                            let vmo_info = sysmem
                                .get_vmo_info(get_vmo_info_request, INF)
                                .expect("GetVmoInfo FIDL")
                                .expect("GetVmoInfo domain");
                            assert_eq!(vmo_info.buffer_collection_id, Some(buffer_collection_id));
                            assert_eq!(vmo_info.buffer_index, Some(buffer_index as u64));
                            assert_eq!(vmo_info.close_weak_asap.is_some(), is_need_weak);

                            assert_eq!(
                                vmo_info.constraints_ok.is_some(),
                                is_constraints_to_check_set
                            );
                            if is_constraints_to_check_set {
                                assert_eq!(vmo_info.constraints_ok, Some(is_constraints_ok));
                            }

                            assert_eq!(
                                vmo_info.single_buffer_settings.is_some(),
                                is_need_single_buffer_settings
                            );
                            if is_need_single_buffer_settings {
                                assert_eq!(
                                    collection_info.settings.as_ref().unwrap(),
                                    vmo_info.single_buffer_settings.as_ref().unwrap()
                                );
                                assert_eq!(
                                    weak_collection_info.settings.as_ref().unwrap(),
                                    vmo_info.single_buffer_settings.as_ref().unwrap()
                                );
                            }

                            assert_eq!(vmo_info.weak_vmo.is_some(), is_need_weak);
                            if is_need_weak {
                                // See get_vmo_info_attenuated_rights for a test that ensures the
                                // passed-in VMO won't have ZX_RIGHT_WRITE.
                                let original_info = collection_info.buffers.as_ref().unwrap()
                                    [buffer_index]
                                    .vmo
                                    .as_ref()
                                    .unwrap()
                                    .basic_info()
                                    .expect("original vmo basic_info");
                                let weak_info = vmo_info
                                    .weak_vmo
                                    .as_ref()
                                    .unwrap()
                                    .basic_info()
                                    .expect("weak vmo basic_info");
                                assert_eq!(
                                    weak_info.rights.bits() & !original_info.rights.bits(),
                                    0
                                );
                            }

                            assert_eq!(
                                vmo_info.vmo_settings_match.is_some(),
                                is_vmo_settings_to_check_set
                            );
                            if is_vmo_settings_to_check_set {
                                assert_eq!(
                                    vmo_info.vmo_settings_match,
                                    Some(
                                        is_vmo_settings_to_check_matching
                                            || is_vmo_settings_to_check_ignore_size
                                    )
                                );
                                is_vmo_settings_to_check_ignore_size =
                                    !is_vmo_settings_to_check_ignore_size;
                            }

                            if buffer_index % 2 == 0 {
                                // For half the buffers, close the last strong VMO before
                                // GetVmoInfo(weak).
                                collection_info.buffers.as_mut().unwrap()[buffer_index].vmo = None;
                                let pending = weak_collection_info.buffers.as_ref().unwrap()
                                    [buffer_index]
                                    .close_weak_asap
                                    .as_ref()
                                    .unwrap()
                                    .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, INF)
                                    .to_result()
                                    .expect("wait close_weak_asap");
                                assert!(pending.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
                            }

                            let dup_weak_vmo = weak_collection_info.buffers.as_ref().unwrap()
                                [buffer_index]
                                .vmo
                                .as_ref()
                                .unwrap()
                                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                .expect("duplicate weak vmo");
                            let weak_vmo_info = sysmem
                                .get_vmo_info(
                                    fsysmem2::AllocatorGetVmoInfoRequest {
                                        vmo: Some(dup_weak_vmo),
                                        ..Default::default()
                                    },
                                    INF,
                                )
                                .expect("weak GetVmoInfo FIDL")
                                .expect("weak GetVmoInfo domain");
                            assert_eq!(
                                weak_vmo_info.buffer_collection_id,
                                Some(buffer_collection_id)
                            );
                            assert_eq!(weak_vmo_info.buffer_index, Some(buffer_index as u64));
                            assert!(weak_vmo_info.close_weak_asap.is_some());

                            if is_need_weak {
                                let dup_weak_vmo_2 = weak_collection_info.buffers.as_ref().unwrap()
                                    [buffer_index]
                                    .vmo
                                    .as_ref()
                                    .unwrap()
                                    .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                    .expect("duplicate weak vmo 2");
                                let weak_get_vmo_info_result = sysmem
                                    .get_vmo_info(
                                        fsysmem2::AllocatorGetVmoInfoRequest {
                                            vmo: Some(dup_weak_vmo_2),
                                            need_weak: Some(true),
                                            ..Default::default()
                                        },
                                        INF,
                                    )
                                    .expect("weak GetVmoInfo need_weak FIDL");
                                assert_eq!(weak_get_vmo_info_result.is_ok(), buffer_index % 2 != 0);
                                if buffer_index % 2 == 0 {
                                    assert_eq!(
                                        weak_get_vmo_info_result.unwrap_err(),
                                        fsysmem2::Error::NoMoreStrongVmoHandles
                                    );
                                }
                            }
                        }
                        // This setting is per-collection not per buffer, so toggle after loop over
                        // buffers.
                        is_vmo_settings_to_check_matching = !is_vmo_settings_to_check_matching;
                    }
                }
            }
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn get_vmo_info_attenuated_rights() {
    let _serial = serial_test_lock();

    let sysmem = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    let token = create_initial_token_v2();
    let weak_token = create_token_under_token_v2(&token);
    weak_token.set_weak().expect("weak_token SetWeak");

    token.get_buffer_collection_id(INF).expect("GetBufferCollectionId");

    let collection = convert_token_to_collection_v2(token);
    let weak_collection = convert_token_to_collection_v2(weak_token);

    let constraints = make_min_camping_constraints_v2(1, 0);
    collection
        .set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest {
            constraints: Some(constraints),
            ..Default::default()
        })
        .expect("collection SetConstraints");

    set_min_camping_constraints_v2(&weak_collection, 0, 0);

    let collection_info = collection
        .wait_for_all_buffers_allocated(INF)
        .expect("collection WaitForAllBuffersAllocated FIDL")
        .expect("collection WaitForAllBuffersAllocated domain")
        .buffer_collection_info
        .unwrap();

    // Wait for the weak collection to also finish.
    weak_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("weak_collection WaitForAllBuffersAllocated FIDL")
        .expect("weak_collection WaitForAllBuffersAllocated domain");

    let original_vmo = collection_info.buffers.as_ref().unwrap()[0]
        .vmo
        .as_ref()
        .unwrap()
        .duplicate_handle(zx::Rights::SAME_RIGHTS)
        .expect("duplicate original vmo");

    let original_info = original_vmo.basic_info().expect("original basic_info");

    // Assert that the original VMO has ZX_RIGHT_WRITE.
    assert!(original_info.rights.contains(zx::Rights::WRITE));

    // Duplicate the VMO but strip ZX_RIGHT_WRITE.
    let restricted_vmo = original_vmo
        .duplicate_handle(original_info.rights - zx::Rights::WRITE)
        .expect("duplicate restricted vmo");

    let restricted_info = restricted_vmo.basic_info().expect("restricted basic_info");
    assert!(!restricted_info.rights.contains(zx::Rights::WRITE));

    // Call GetVmoInfo with the restricted VMO.
    let vmo_info = sysmem
        .get_vmo_info(
            fsysmem2::AllocatorGetVmoInfoRequest {
                vmo: Some(restricted_vmo),
                need_weak: Some(true),
                ..Default::default()
            },
            INF,
        )
        .expect("GetVmoInfo FIDL")
        .expect("GetVmoInfo domain");

    let weak_vmo = vmo_info.weak_vmo.expect("weak_vmo should be set");
    let weak_info = weak_vmo.basic_info().expect("weak basic_info");

    // The returned weak VMO must also lack ZX_RIGHT_WRITE.
    assert!(!weak_info.rights.contains(zx::Rights::WRITE));
}

#[cfg_attr(test, test)]
pub(crate) fn weak_set_weak_ok_never_sent_fails() {
    let _serial = serial_test_lock();

    // SetWeakOk never sent means WaitForAllBuffersAllocated should fail if the collection is weak.
    // However, since SetWeak implies SetWeakOk, to test this we have to SetWeak via a parent Node.
    let parent_token = create_initial_token_v2();
    // We need at least one strong Node until allocation is done, to avoid all-weak causing zero
    // strong VMOs causing LogicalBufferCollection failure. This node could get VMOs and then become
    // weak without breaking this test, but that aspect is covered in a different test.
    let strong_child_token = create_token_under_token_v2(&parent_token);
    parent_token.set_weak().expect("SetWeak");
    let weak_child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let weak_child_collection = convert_token_to_collection_v2(weak_child_token);
    set_picky_constraints_v2(&parent_collection, zx::system_get_page_size() as u64);
    set_picky_constraints_v2(&weak_child_collection, zx::system_get_page_size() as u64);
    parent_collection.sync(INF).expect("parent_collection Sync");
    weak_child_collection.sync(INF).expect("weak_child_collection Sync");

    let child_result = weak_child_collection.wait_for_all_buffers_allocated(INF);
    // Failure expected because neither SetWeakOk nor SetWeak were ever sent via
    // weak_child_collection, but weak_child_collection is weak because parent was weak at the time
    // the child was created.
    assert!(!matches!(child_result, Ok(Ok(_))));
    // We never did anything with strong_child_token, to verify that WaitForAllBuffersAllocated on
    // a weak collection without SetWeakOk fails even if not all Nodes have become ready for
    // allocation yet (failure can and should be before any actual waiting).
    drop(strong_child_token);
}

#[cfg_attr(test, test)]
pub(crate) fn weak_set_weak_ok_sent_succeeds() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    // We need at least one strong Node until initial allocation.
    let strong_child_token = create_token_under_token_v2(&parent_token);
    parent_token.set_weak().expect("SetWeak");
    let child_token = create_token_under_token_v2(&parent_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);
    let strong_child_collection = convert_token_to_collection_v2(strong_child_token);
    set_picky_constraints_v2(&parent_collection, zx::system_get_page_size() as u64);
    set_picky_constraints_v2(&child_collection, zx::system_get_page_size() as u64);
    set_picky_constraints_v2(&strong_child_collection, zx::system_get_page_size() as u64);
    parent_collection.sync(INF).expect("parent_collection Sync");
    child_collection.sync(INF).expect("child_collection Sync");
    strong_child_collection.sync(INF).expect("strong_child_collection Sync");

    // Sending SetWeakOk as late as allowed.
    child_collection
        .set_weak_ok(fsysmem2::NodeSetWeakOkRequest::default())
        .expect("child_collection SetWeakOk");
    child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child_collection WaitForAllBuffersAllocated FIDL")
        .expect("child_collection WaitForAllBuffersAllocated domain");
}

#[cfg_attr(test, test)]
pub(crate) fn weak_set_weak_ok_too_late_fails() {
    let _serial = serial_test_lock();

    let token = create_initial_token_v2();
    let collection = convert_token_to_collection_v2(token);
    set_picky_constraints_v2(&collection, zx::system_get_page_size() as u64);
    collection
        .wait_for_all_buffers_allocated(INF)
        .expect("WaitForAllBuffersAllocated FIDL")
        .expect("WaitForAllBuffersAllocated domain");
    // Sending SetWeakOk one-way message works, but the Sync call after doesn't, because the server
    // fails the collection on reception of SetWeakOk since it arrives after
    // WaitForAllBuffersAllocated.
    collection.set_weak_ok(fsysmem2::NodeSetWeakOkRequest::default()).expect("SetWeakOk one-way");
    assert!(collection.sync(INF).is_err());
}

#[cfg_attr(test, test)]
pub(crate) fn weak_set_weak_sparse_buffer_set() {
    let _serial = serial_test_lock();

    const BUFFER_COUNT: usize = 10;
    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);
    child_token.set_weak().expect("child_token SetWeak");

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);
    set_min_camping_constraints_v2(&parent_collection, 0, 0);
    set_min_camping_constraints_v2(&child_collection, BUFFER_COUNT as u32, 0);
    parent_collection.sync(INF).expect("parent_collection Sync");
    child_collection.sync(INF).expect("child_collection Sync");

    let mut parent_info = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated domain")
        .buffer_collection_info
        .unwrap();
    assert_eq!(parent_info.buffers.as_ref().unwrap().len(), BUFFER_COUNT);

    let (dropped_2_client, dropped_2_server) = zx::EventPair::create();
    parent_collection
        .attach_lifetime_tracking(fsysmem2::BufferCollectionAttachLifetimeTrackingRequest {
            server_end: Some(dropped_2_server),
            buffers_remaining: Some((BUFFER_COUNT - 2) as u32),
            ..Default::default()
        })
        .expect("AttachLifetimeTracking");

    parent_info.buffers.as_mut().unwrap()[0].vmo = None;
    parent_info.buffers.as_mut().unwrap()[BUFFER_COUNT - 1].vmo = None;

    // parent_collection is a strong Node, so keeps the logical buffers alive.
    let wait_res = dropped_2_client.wait_one(
        zx::Signals::EVENTPAIR_PEER_CLOSED,
        zx::MonotonicInstant::after(zx::MonotonicDuration::from_millis(50)),
    );
    assert_eq!(wait_res.to_result(), Err(zx::Status::TIMED_OUT));

    // Close the parent_collection strong Node to let the first and last buffer get cleaned up in
    // sysmem.
    parent_collection.release().expect("parent_collection Release");
    drop(parent_collection);

    let pending = dropped_2_client
        .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, INF)
        .to_result()
        .expect("wait dropped_2_client");
    assert!(pending.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));

    // Sending SetWeakOk as late as allowed (just before WaitForAllBuffersAllocated).
    child_collection
        .set_weak_ok(fsysmem2::NodeSetWeakOkRequest::default())
        .expect("child_collection SetWeakOk");
    let child_info = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated domain")
        .buffer_collection_info
        .unwrap();
    let child_buffers = child_info.buffers.as_ref().unwrap();

    // First and last buffer expected to be absent.
    let first_buffer = &child_buffers[0];
    assert!(first_buffer.vmo.is_none());
    assert!(first_buffer.close_weak_asap.is_none());
    let last_buffer = &child_buffers[BUFFER_COUNT - 1];
    assert!(last_buffer.vmo.is_none());
    assert!(last_buffer.close_weak_asap.is_none());

    // All other buffers expected to be present, along with close_weak_asap client ends.
    for buffer in &child_buffers[1..BUFFER_COUNT - 1] {
        assert!(buffer.vmo.as_ref().is_some_and(|v| !v.is_invalid()));
        assert!(buffer.close_weak_asap.as_ref().is_some_and(|e| !e.is_invalid()));
    }
}

#[cfg_attr(test, test)]
pub(crate) fn weak_zero_strong_nodes_before_ready_for_allocation_fails() {
    let _serial = serial_test_lock();

    // In the "pass" case we won't wait anywhere near this long.
    const WAIT_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);
    // The expected failure is allowed to be async, so we need to wait for the failure to happen
    // while a weak Node is preventing allocation by not being ready yet.
    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);
    child_token.set_weak().expect("child_token SetWeak");
    let child_collection = convert_token_to_collection_v2(child_token);
    child_collection.sync(INF).expect("child_collection Sync");
    parent_token.release().expect("parent_token Release");
    // Closing the last strong Node before initial allocation is expected to cause
    // LogicalBufferCollection failure. This can be thought of as essentially equivalent to how
    // closing the last strong VMO causes LogicalBufferCollection failure, since at this point
    // there can be no strong VMOs yet. The sysmem internal mechanism differs for this case so we
    // test it separately.
    drop(parent_token);

    let start_wait = zx::MonotonicInstant::get();
    loop {
        // Give up after WAIT_DURATION.
        assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
        if child_collection.sync(INF).is_ok() {
            // Closing strong parent_token takes effect async; try again.
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
        } else {
            // Expected failure seen - pass.
            break;
        }
    }
}

#[cfg_attr(test, test)]
pub(crate) fn weak_close_weak_asap_signaled() {
    let _serial = serial_test_lock();

    const BUFFER_COUNT: usize = 10;
    const WAIT_DURATION: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(10);

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);
    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);
    set_min_camping_constraints_v2(&parent_collection, 0, 0);
    child_collection.set_weak().expect("child_collection SetWeak");
    set_min_camping_constraints_v2(&child_collection, BUFFER_COUNT as u32, 0);

    let mut parent_info = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated domain")
        .buffer_collection_info
        .unwrap();
    let mut child_info = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated domain")
        .buffer_collection_info
        .unwrap();

    let buffer_count = parent_info.buffers.as_ref().unwrap().len();
    assert_eq!(buffer_count, child_info.buffers.as_ref().unwrap().len());

    for buffer_index in 0..buffer_count {
        let parent_buffer = &parent_info.buffers.as_ref().unwrap()[buffer_index];
        assert!(parent_buffer.vmo.as_ref().is_some_and(|v| !v.is_invalid()));
        // This is a strong VMO, so no close_weak_asap.
        assert!(parent_buffer.close_weak_asap.is_none());

        let child_buffer = &child_info.buffers.as_ref().unwrap()[buffer_index];
        assert!(child_buffer.vmo.as_ref().is_some_and(|v| !v.is_invalid()));
        // This is a weak VMO, so close_weak_asap present.
        assert!(child_buffer.close_weak_asap.as_ref().is_some_and(|e| !e.is_invalid()));
    }

    // Drop the strong parent Node, which leaves only parent_info holding the only strong VMOs.
    parent_collection.release().expect("parent_collection Release");
    drop(parent_collection);
    // Give a moment for LogicalBufferCollection to fail, in case it incorrectly fails at this
    // point.
    nanosleep_duration(zx::MonotonicDuration::from_millis(100));
    // The LogicalBufferCollection isn't failed at this point.
    child_collection.sync(INF).expect("child_collection Sync");

    let is_peer_closed_now = |ep: &zx::EventPair| -> bool {
        match ep.wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST) {
            zx::WaitResult::Ok(pending) | zx::WaitResult::TimedOut(pending) => {
                pending.contains(zx::Signals::EVENTPAIR_PEER_CLOSED)
            }
            other => panic!("unexpected wait_one result: {other:?}"),
        }
    };

    for buffer_index in 0..buffer_count {
        let close_weak_asap =
            child_info.buffers.as_ref().unwrap()[buffer_index].close_weak_asap.as_ref().unwrap();
        assert!(!is_peer_closed_now(close_weak_asap));
    }

    let (sysmem_parent_vmos_gone_client, sysmem_parent_vmos_gone_server) = zx::EventPair::create();
    child_collection
        .attach_lifetime_tracking(fsysmem2::BufferCollectionAttachLifetimeTrackingRequest {
            server_end: Some(sysmem_parent_vmos_gone_server),
            buffers_remaining: Some(0),
            ..Default::default()
        })
        .expect("AttachLifetimeTracking");

    for buffer_index in 0..buffer_count {
        // Close 1 strong VMO.
        parent_info.buffers.as_mut().unwrap()[buffer_index].vmo = None;
        let close_weak_asap =
            child_info.buffers.as_ref().unwrap()[buffer_index].close_weak_asap.as_ref().unwrap();
        let start_wait = zx::MonotonicInstant::get();
        loop {
            assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
            if !is_peer_closed_now(close_weak_asap) {
                nanosleep_duration(zx::MonotonicDuration::from_millis(10));
                // Not signaled yet; try again until WAIT_DURATION elapsed.
                continue;
            }
            // Signaled as expected.
            break;
        }
        if buffer_index < buffer_count - 1 {
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
            // LogicalBufferCollection not failed since at least one strong VMO remains.
            child_collection.sync(INF).expect("child_collection Sync while strong VMO remains");
        }
    }

    let start_wait = zx::MonotonicInstant::get();
    loop {
        assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
        if child_collection.sync(INF).is_ok() {
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
            continue;
        }
        // Closing last strong VMO caused LogicalBufferCollection failure as expected.
        break;
    }

    // Sysmem hasn't cleaned up all its parent VMOs yet because the weak VMOs have not yet been
    // closed.
    nanosleep_duration(zx::MonotonicDuration::from_millis(10));
    assert!(!is_peer_closed_now(&sysmem_parent_vmos_gone_client));

    // Close all but one weak VMO.
    for buffer in &mut child_info.buffers.as_mut().unwrap()[..buffer_count - 1] {
        buffer.vmo = None;
    }

    // Sysmem hasn't cleaned up all its parent VMOs yet because the weak VMOs have not yet been
    // closed.
    nanosleep_duration(zx::MonotonicDuration::from_millis(10));
    assert!(!is_peer_closed_now(&sysmem_parent_vmos_gone_client));

    child_info.buffers.as_mut().unwrap()[buffer_count - 1].vmo = None;
    let start_wait = zx::MonotonicInstant::get();
    loop {
        assert!(zx::MonotonicInstant::get() < start_wait + WAIT_DURATION);
        if !is_peer_closed_now(&sysmem_parent_vmos_gone_client) {
            nanosleep_duration(zx::MonotonicDuration::from_millis(10));
            continue;
        }
        // Sysmem cleaned up parent VMOs as expected.
        break;
    }
}

#[cfg_attr(test, test)]
pub(crate) fn log_weak_leak_does_not_crash_sysmem() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);
    child_token.set_weak().expect("child_token SetWeak");

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);
    set_min_camping_constraints_v2(&parent_collection, 0, 0);
    set_min_camping_constraints_v2(&child_collection, 1, 0);
    child_collection
        .set_weak_ok(fsysmem2::NodeSetWeakOkRequest::default())
        .expect("child_collection SetWeakOk");

    let child_info = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated domain")
        .buffer_collection_info
        .unwrap();
    let buffers = child_info.buffers.as_ref().unwrap();
    assert_eq!(buffers.len(), 1);
    assert!(buffers[0].vmo.is_some());
    assert!(buffers[0].close_weak_asap.is_some());

    drop(parent_collection);
    // Only thing keeping LogicalBufferCollection alive is child_info.buffers[0].vmo which is a
    // weak VMO. Sysmem will complain loudly to the log in 5 seconds.
    nanosleep_duration(zx::MonotonicDuration::from_seconds(6));
    // Make sure sysmem didn't crash.
    let _extra_token = create_initial_token_v2();
    drop(child_info);
}

#[cfg_attr(test, test)]
pub(crate) fn set_weak_ok_for_child_nodes_also() {
    let _serial = serial_test_lock();

    // Strong Node, because we need a strong node at least until allocation, else
    // LogicalBufferCollection will intentionally fail.
    let parent_token = create_initial_token_v2();

    // Weak Node.
    let child1_token = create_token_under_token_v2(&parent_token);
    child1_token.set_weak().expect("child1_token SetWeak");
    child1_token
        .set_weak_ok(fsysmem2::NodeSetWeakOkRequest {
            for_child_nodes_also: Some(true),
            ..Default::default()
        })
        .expect("child1_token SetWeakOk");

    let child2_token = create_token_under_token_v2(&child1_token);

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child1_collection = convert_token_to_collection_v2(child1_token);
    let child2_collection = convert_token_to_collection_v2(child2_token);

    set_min_camping_constraints_v2(&parent_collection, 1, 0);
    set_min_camping_constraints_v2(&child1_collection, 1, 0);
    set_min_camping_constraints_v2(&child2_collection, 1, 0);

    let parent_wait_result = parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated domain");
    let child1_wait_result = child1_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child1 WaitForAllBuffersAllocated FIDL")
        .expect("child1 WaitForAllBuffersAllocated domain");
    let child2_wait_result = child2_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child2 WaitForAllBuffersAllocated FIDL")
        .expect("child2 WaitForAllBuffersAllocated domain");

    assert!(
        parent_wait_result.buffer_collection_info.unwrap().buffers.unwrap()[0]
            .close_weak_asap
            .is_none()
    );
    assert!(
        child1_wait_result.buffer_collection_info.unwrap().buffers.unwrap()[0]
            .close_weak_asap
            .is_some()
    );
    assert!(
        child2_wait_result.buffer_collection_info.unwrap().buffers.unwrap()[0]
            .close_weak_asap
            .is_some()
    );

    // Allocation success means child2 didn't cause LogicalBufferCollection failure, despite not
    // sending SetWeakOk itself, thanks to child1 sending SetWeakOk(for_child_nodes_also=true).
}

#[cfg_attr(test, test)]
pub(crate) fn set_weak_no_usage_has_close_weak_asap() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);
    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);
    child_collection.set_weak().expect("child_collection SetWeak");
    set_min_camping_constraints_v2(&parent_collection, 1, 0);
    set_empty_constraints_v2(&child_collection);

    parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated domain");
    let child_wait_result = child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated domain");

    let vmo_buffer = &child_wait_result.buffer_collection_info.unwrap().buffers.unwrap()[0];
    // Empty constraints; no usage bits; no vmo provided.
    assert!(vmo_buffer.vmo.is_none());
    // Despite empty constraints, weak --> we get close_weak_asap.
    assert!(vmo_buffer.close_weak_asap.is_some());
}

#[cfg_attr(test, test)]
#[allow(deprecated)]
pub(crate) fn set_weak_ok_for_child_nodes_also_allows_sysmem1_child() {
    let _serial = serial_test_lock();

    let parent_token = create_initial_token_v2();
    let child_token = create_token_under_token_v2(&parent_token);

    // The implicit SetWeakOk as part of SetWeak is only for this node.
    child_token.set_weak().expect("child_token SetWeak");
    // Explicitly SetWeakOk to get for_child_nodes_also=true.
    child_token
        .set_weak_ok(fsysmem2::NodeSetWeakOkRequest {
            for_child_nodes_also: Some(true),
            ..Default::default()
        })
        .expect("child_token SetWeakOk");

    // This token must be created after for_child_nodes_also=true above, for that to take effect
    // for this node.
    let child_token_v2 = create_token_under_token_v2(&child_token);

    // Treat v2 token channel as v1 token (server serves both protocols on the same channel).
    let child_token_v1: ClientEnd<fsysmem::BufferCollectionTokenMarker> =
        ClientEnd::new(child_token_v2.into_channel());

    // Convert child_token_v1 into v1 BufferCollection.
    let (v1_collection_client, v1_collection_server) =
        create_endpoints::<fsysmem::BufferCollectionMarker>();
    let child_collection_v1 =
        fsysmem::BufferCollectionSynchronousProxy::new(v1_collection_client.into_channel());
    let allocator = connect_to_protocol_sync::<fsysmem::AllocatorMarker>()
        .expect("connect to fuchsia.sysmem.Allocator");
    allocator
        .bind_shared_collection(child_token_v1, v1_collection_server)
        .expect("v1 BindSharedCollection");

    let parent_collection = convert_token_to_collection_v2(parent_token);
    let child_collection = convert_token_to_collection_v2(child_token);

    set_min_camping_constraints_v2(&parent_collection, 1, 0);
    set_min_camping_constraints_v2(&child_collection, 1, 0);

    child_collection_v1
        .set_constraints(false, &sysmem_version::default_v1_buffer_collection_constraints())
        .expect("v1 SetConstraints");

    parent_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("parent WaitForAllBuffersAllocated FIDL")
        .expect("parent WaitForAllBuffersAllocated domain");
    child_collection
        .wait_for_all_buffers_allocated(INF)
        .expect("child WaitForAllBuffersAllocated FIDL")
        .expect("child WaitForAllBuffersAllocated domain");
    let (v1_status, _v1_info) = child_collection_v1
        .wait_for_buffers_allocated(INF)
        .expect("v1 WaitForBuffersAllocated FIDL");
    zx::Status::ok(v1_status).expect("v1 WaitForBuffersAllocated status");

    // Despite inability to deliver close_weak_asap to a v1 Node that's weak, because the weak v1
    // Node is covered by a v2 parent node that SetWeakOk(for_child_nodes_also=true), the v1 weak
    // child Node did not cause allocation failure.
}

#[cfg_attr(test, test)]
pub(crate) fn set_debug_client_info_no_id_is_fine() {
    let _serial = serial_test_lock();

    let token = create_initial_token_v2();
    let token_set_debug_info_request = fsysmem2::NodeSetDebugClientInfoRequest {
        name: Some("foo".to_string()),
        ..Default::default()
    };
    debug_assert!(token_set_debug_info_request.id.is_none());
    token.set_debug_client_info(&token_set_debug_info_request).expect("token SetDebugClientInfo");
    token.sync(INF).expect("token Sync");

    let allocator = connect_to_sysmem_service_v2().expect("connect_to_sysmem_service_v2");
    let allocator_set_debug_info_request = fsysmem2::AllocatorSetDebugClientInfoRequest {
        name: Some("foo".to_string()),
        ..Default::default()
    };
    debug_assert!(allocator_set_debug_info_request.id.is_none());
    allocator
        .set_debug_client_info(&allocator_set_debug_info_request)
        .expect("allocator SetDebugClientInfo");
    let allocator_server_koid = get_related_koid(token.as_channel().as_handle_ref());
    assert_ne!(zx::sys::ZX_KOID_INVALID, allocator_server_koid.raw_koid());
    let validate_request = fsysmem2::AllocatorValidateBufferCollectionTokenRequest {
        token_server_koid: Some(allocator_server_koid.raw_koid()),
        ..Default::default()
    };
    let allocator_validate_result = allocator
        .validate_buffer_collection_token(&validate_request, INF)
        .expect("ValidateBufferCollectionToken");
    assert_eq!(allocator_validate_result.is_known, Some(true));

    let group = create_group_under_token_v2(&token);
    let group_set_debug_info_request = fsysmem2::NodeSetDebugClientInfoRequest {
        name: Some("foo".to_string()),
        ..Default::default()
    };
    debug_assert!(group_set_debug_info_request.id.is_none());
    group.set_debug_client_info(&group_set_debug_info_request).expect("group SetDebugClientInfo");
    group.sync(INF).expect("group Sync");

    let collection = convert_token_to_collection_v2(token);
    let collection_set_debug_info_request = fsysmem2::NodeSetDebugClientInfoRequest {
        name: Some("foo".to_string()),
        ..Default::default()
    };
    debug_assert!(collection_set_debug_info_request.id.is_none());
    collection
        .set_debug_client_info(&collection_set_debug_info_request)
        .expect("collection SetDebugClientInfo");
    collection.sync(INF).expect("collection Sync");
}

#[cfg(not(test))]
pub(crate) const BOOTFS_TESTS: &[sysmem_test_common::BootfsTest] = sysmem_test_common::bootfs_tests![
    group_prefers_first_child_v2,
    group_priority_v2,
    group_mini_stress_v2,
    skip_unreachable_child_selections_v2,
    group_child_selection_combination_count_limit_v2,
    group_create_children_sync_v2,
    set_verbose_logging_v2,
    pixel_format_do_not_care_success_v2,
    pixel_format_do_not_care_multiple_pixel_formats_fails_v2,
    pixel_format_do_not_care_unconstrained_fails_v2,
    color_space_do_not_care_success_v2,
    pixel_format_do_not_care_one_color_space_else_fails_v2,
    color_space_do_not_care_unconstrained_color_space_removes_pixel_format_v2,
    vmo_inspect_right,
    get_buffer_collection_id,
    get_vmo_info,
    get_vmo_info_attenuated_rights,
    weak_set_weak_ok_never_sent_fails,
    weak_set_weak_ok_sent_succeeds,
    weak_set_weak_ok_too_late_fails,
    weak_set_weak_sparse_buffer_set,
    weak_zero_strong_nodes_before_ready_for_allocation_fails,
    weak_close_weak_asap_signaled,
    log_weak_leak_does_not_crash_sysmem,
    set_weak_ok_for_child_nodes_also,
    set_weak_no_usage_has_close_weak_asap,
    set_weak_ok_for_child_nodes_also_allows_sysmem1_child,
    set_debug_client_info_no_id_is_fine,
];
