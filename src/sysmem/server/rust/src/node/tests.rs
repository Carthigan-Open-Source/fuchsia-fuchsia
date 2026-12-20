// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;

use fidl::endpoints::{Proxy as _, create_endpoints, create_proxy};
#[allow(deprecated)]
use fidl_fuchsia_sysmem as fsysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use fuchsia_inspect as inspect;
use futures::StreamExt as _;

use crate::koid_util::get_handle_koids;
use crate::node::{CollectionServerEnd, NodeOwner, TokenServerEnd, on_buffers_allocated, token};
use crate::node_properties::{
    AllocationResult, ClientDebugInfo, ConnectionVersion, ErrorPropagationMode,
    MAX_LIFETIME_SERVER_ENDS, NodeId, NodeTree,
};

struct MockOwner {
    tree: NodeTree,
    scope: fasync::Scope,
    inspector: inspect::Inspector,
    collection_id: u64,
    verbose_logging: bool,
    name: Option<(u32, String)>,
    tokens_by_koid: HashMap<zx::Koid, NodeId>,
    dependency_ready_calls: usize,
    strong_zero_calls: usize,
    root_failed_calls: usize,
    attached_lifetime: Vec<(zx::EventPair, u32)>,
    must_match_table: HashMap<zx::Koid, fsysmem2::SingleBufferSettings>,
    weak_vmo_pool: HashMap<u32, (zx::Vmo, zx::EventPair)>,
}

impl MockOwner {
    fn new(collection_id: u64) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            tree: NodeTree::new(),
            scope: fasync::Scope::new(),
            inspector: inspect::Inspector::default(),
            collection_id,
            verbose_logging: false,
            name: None,
            tokens_by_koid: HashMap::new(),
            dependency_ready_calls: 0,
            strong_zero_calls: 0,
            root_failed_calls: 0,
            attached_lifetime: Vec::new(),
            must_match_table: HashMap::new(),
            weak_vmo_pool: HashMap::new(),
        }))
    }

    /// Simulates `LogicalBufferCollection::bind_shared_collection` using token channel koid lookup.
    fn bind_shared_collection(
        owner: &Rc<RefCell<Self>>,
        token_client_ch: zx::Channel,
        collection_request: CollectionServerEnd,
        allocator_debug_info: Option<ClientDebugInfo>,
    ) -> bool {
        let koids =
            get_handle_koids(token_client_ch.as_handle_ref(), zx::ObjectType::CHANNEL).unwrap();
        let node_id = {
            let o = owner.borrow();
            let Some(&id) = o.tokens_by_koid.get(&koids.that_end) else {
                return false;
            };
            id
        };
        {
            let mut o = owner.borrow_mut();
            let props = o.tree_mut().get_mut(node_id).unwrap();
            let tok = props.node_state_mut().as_token_mut().unwrap();
            if tok.set_buffer_collection_request(collection_request) {
                if let Some(info) = allocator_debug_info {
                    tok.queue_allocator_client_debug_info(info);
                }
            }
        }
        // Drop `token_client_ch` to trigger drain-before-convert on the server side.
        drop(token_client_ch);
        true
    }
}

impl NodeOwner for MockOwner {
    fn tree(&self) -> &NodeTree {
        &self.tree
    }
    fn tree_mut(&mut self) -> &mut NodeTree {
        &mut self.tree
    }
    fn buffer_collection_id(&self) -> u64 {
        self.collection_id
    }
    fn is_verbose_logging(&self) -> bool {
        self.verbose_logging
    }
    fn set_name(&mut self, priority: u32, name: String) {
        if self.name.as_ref().is_none_or(|(p, _)| priority > *p) {
            self.name = Some((priority, name));
        }
    }
    fn set_debug_timeout_log_deadline(&mut self, _deadline: zx::MonotonicInstant) {}
    fn set_verbose_logging(&mut self) {
        self.verbose_logging = true;
    }
    fn inspect_node(&self) -> &inspect::Node {
        self.inspector.root()
    }
    fn on_dependency_ready(owner: &Rc<RefCell<Self>>) {
        owner.borrow_mut().dependency_ready_calls += 1;
    }
    fn on_strong_node_count_zero(owner: &Rc<RefCell<Self>>) {
        owner.borrow_mut().strong_zero_calls += 1;
    }
    fn on_root_failed(&mut self) {
        self.root_failed_calls += 1;
    }
    fn attach_lifetime_tracking(&mut self, server_end: zx::EventPair, buffers_remaining: u32) {
        self.attached_lifetime.push((server_end, buffers_remaining));
    }
    fn find_must_match_settings(
        &self,
        vmo_koid: zx::Koid,
    ) -> Option<fsysmem2::SingleBufferSettings> {
        self.must_match_table.get(&vmo_koid).cloned()
    }
    fn create_weak_vmo(
        &mut self,
        buffer_index: u32,
        _client_debug_info: &ClientDebugInfo,
    ) -> Result<Option<zx::Vmo>, zx::Status> {
        match self.weak_vmo_pool.get(&buffer_index) {
            Some((vmo, _)) => Ok(Some(vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)?)),
            None => Ok(None),
        }
    }
    fn dup_close_weak_asap_client_end(
        &mut self,
        buffer_index: u32,
    ) -> Result<Option<zx::EventPair>, zx::Status> {
        match self.weak_vmo_pool.get(&buffer_index) {
            Some((_, ep)) => Ok(Some(ep.duplicate_handle(zx::Rights::SAME_RIGHTS)?)),
            None => Ok(None),
        }
    }
    fn track_token_koid(
        &mut self,
        server_koid: zx::Koid,
        _owner: &Rc<RefCell<Self>>,
        node_id: NodeId,
    ) -> bool {
        self.tokens_by_koid.insert(server_koid, node_id);
        false
    }
    fn untrack_token_koid(&mut self, server_koid: zx::Koid) {
        self.tokens_by_koid.remove(&server_koid);
    }
    fn spawn_local_task(&self, fut: impl Future<Output = ()> + 'static) -> fasync::Task<()> {
        self.scope.compute_local(fut)
    }
    fn log_client_info(&self, _node_id: Option<NodeId>, _msg: &str) {}
    fn log_client_error(&self, _node_id: Option<NodeId>, _msg: &str) {}
    fn log_constraints(&self, _node_id: NodeId) {}
    fn attach_speculative_oplock(
        &mut self,
        _node_id: NodeId,
        _oplock_request: fidl::endpoints::ServerEnd<fsysmem2::ConstraintsOplockMarker>,
    ) {
    }
    fn opt_in_to_constraints_oplock(&mut self, _node_id: NodeId, _server_end: zx::EventPair) {}
    fn attach_cached_subtree(
        _owner: &Rc<RefCell<Self>>,
        _node_id: NodeId,
        _oplock: fidl::endpoints::ClientEnd<fsysmem2::ConstraintsOplockMarker>,
    ) {
    }
}

#[fuchsia::test]
#[allow(deprecated)]
async fn token_v1_v2_multiplexing_and_versioned_epitaphs() {
    let owner = MockOwner::new(777);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (v1_client, v1_server) = create_endpoints::<fsysmem::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V1(v1_server));

    // Start by speaking V1 on the channel.
    let v1_proxy = v1_client.into_proxy();
    v1_proxy.set_name(10, "from-v1").unwrap();
    v1_proxy.sync().await.unwrap();
    assert_eq!(owner.borrow().name.as_ref(), Some(&(10, "from-v1".to_string())));
    assert_eq!(
        owner.borrow().tree().get(root_id).unwrap().connection_version(),
        ConnectionVersion::Version1
    );

    // Re-wrap the EXACT SAME client channel as a V2 BufferCollectionToken and speak V2!
    let ch = v1_proxy.into_channel().unwrap().into_zx_channel();
    let v2_proxy = fsysmem2::BufferCollectionTokenProxy::new(fasync::Channel::from_channel(ch));
    let id_resp = v2_proxy.get_buffer_collection_id().await.unwrap();
    assert_eq!(id_resp.buffer_collection_id, Some(777));
    assert_eq!(
        owner.borrow().tree().get(root_id).unwrap().connection_version(),
        ConnectionVersion::Version2
    );

    // Violate protocol on V2 (DuplicateSync with mask 0) -> V2 epitaph MUST be ZX_ERR_INTERNAL.
    let err = v2_proxy
        .duplicate_sync(&fsysmem2::BufferCollectionTokenDuplicateSyncRequest {
            rights_attenuation_masks: Some(vec![zx::Rights::empty()]),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
            ..
        }
    ));

    // Now test V1 epitaph: DuplicateSyncV1 with mask 0 -> V1 epitaph MUST be ZX_ERR_INVALID_ARGS.
    let owner2 = MockOwner::new(778);
    let root2 = owner2.borrow_mut().tree_mut().new_root(None);
    let (v1_proxy2, v1_server2) = create_proxy::<fsysmem::BufferCollectionTokenMarker>();
    token::create_token(&owner2, root2, TokenServerEnd::V1(v1_server2));
    let err2 = v1_proxy2.duplicate_sync(&[zx::Rights::empty()]).await.unwrap_err();
    assert!(matches!(
        err2,
        fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INVALID_ARGS)),
            ..
        }
    ));
}

#[fuchsia::test]
async fn pipelined_duplicate_and_bind_shared_collection_drains_before_convert() {
    let owner = MockOwner::new(100);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (root_tok, root_server) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(root_server));

    // Pipeline SetDebugClientInfo + Duplicate WITHOUT waiting for Sync, then immediately hand the
    // token channel to BindSharedCollection AND immediately pipeline SetConstraints on the new
    // BufferCollection channel!
    root_tok
        .set_debug_client_info(&fsysmem2::NodeSetDebugClientInfoRequest {
            name: Some("token-name".to_string()),
            id: Some(11),
            ..Default::default()
        })
        .unwrap();
    let (dup_tok, dup_server) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    root_tok
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(dup_server),
            ..Default::default()
        })
        .unwrap();

    let (bc_proxy, bc_server) = create_proxy::<fsysmem2::BufferCollectionMarker>();
    let root_ch = root_tok.into_channel().unwrap().into_zx_channel();
    assert!(MockOwner::bind_shared_collection(
        &owner,
        root_ch,
        CollectionServerEnd::V2(bc_server),
        Some(ClientDebugInfo { name: "allocator-override".to_string(), id: 22 }),
    ));

    // Immediately pipeline SetConstraints on the collection before token drain completes.
    bc_proxy.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest::default()).unwrap();
    bc_proxy.sync().await.unwrap();

    // Verify:
    // 1. Queued `Duplicate` ran BEFORE conversion, so the duplicate token is alive and responds.
    dup_tok.sync().await.unwrap();
    // 2. Root node is now a `Collection`, with `SetConstraints` applied and allocator debug info
    //    taking priority over the token's `SetDebugClientInfo`.
    {
        let o = owner.borrow();
        let root = o.tree().get(root_id).unwrap();
        assert!(root.node_state().as_collection().is_some());
        assert!(root.has_constraints());
        assert_eq!(root.client_debug_info.name, "allocator-override");
        assert_eq!(root.client_debug_info.id, 22);
        assert_eq!(root.child_count(), 1);
        // Child inherited "token-name" (from before allocator override ran!).
        let child = o.tree().get(root.child(0)).unwrap();
        assert_eq!(child.client_debug_info.name, "token-name");
        assert_eq!(child.client_debug_info.id, 11);
    }

    // Cleanly close so scope shuts down cleanly.
    dup_tok.release().unwrap();
    bc_proxy.release().unwrap();
}

#[fuchsia::test]
async fn dispensable_and_attach_token_failure_isolation() {
    let owner = MockOwner::new(200);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (root_tok, root_server) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(root_server));

    // Create a dispensable child token and bind both root and child to BufferCollections.
    let resp = root_tok
        .duplicate_sync(&fsysmem2::BufferCollectionTokenDuplicateSyncRequest {
            rights_attenuation_masks: Some(vec![zx::Rights::SAME_RIGHTS]),
            ..Default::default()
        })
        .await
        .unwrap();
    let disp_tok = resp.tokens.unwrap().into_iter().next().unwrap().into_proxy();
    disp_tok.set_dispensable().unwrap();
    disp_tok.sync().await.unwrap();

    let (root_bc, root_bc_srv) = create_proxy::<fsysmem2::BufferCollectionMarker>();
    let (disp_bc, disp_bc_srv) = create_proxy::<fsysmem2::BufferCollectionMarker>();
    assert!(MockOwner::bind_shared_collection(
        &owner,
        root_tok.into_channel().unwrap().into_zx_channel(),
        CollectionServerEnd::V2(root_bc_srv),
        None,
    ));
    assert!(MockOwner::bind_shared_collection(
        &owner,
        disp_tok.into_channel().unwrap().into_zx_channel(),
        CollectionServerEnd::V2(disp_bc_srv),
        None,
    ));
    root_bc.sync().await.unwrap();
    disp_bc.sync().await.unwrap();

    // Mark both as logically allocated (simulating completed initial allocation).
    let disp_id = owner.borrow().tree().get(root_id).unwrap().child(0);
    assert_eq!(
        owner.borrow().tree().get(disp_id).unwrap().error_propagation_mode,
        ErrorPropagationMode::PropagateBeforeAllocation
    );
    owner.borrow_mut().tree_mut().get_mut(root_id).unwrap().set_buffers_logically_allocated();
    owner.borrow_mut().tree_mut().get_mut(disp_id).unwrap().set_buffers_logically_allocated();

    // Also attach a token via `root_bc.attach_token`.
    let (attached_tok, attached_srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    root_bc
        .attach_token(fsysmem2::BufferCollectionAttachTokenRequest {
            rights_attenuation_mask: Some(zx::Rights::READ),
            token_request: Some(attached_srv),
            ..Default::default()
        })
        .unwrap();
    attached_tok.sync().await.unwrap();
    let attached_id = owner.borrow().tree().get(root_id).unwrap().child(1);
    assert_eq!(
        owner.borrow().tree().get(attached_id).unwrap().error_propagation_mode,
        ErrorPropagationMode::DoNotPropagate
    );

    // Unexpectedly drop `disp_bc` (without Release) after allocation -> ONLY `disp_id` fails!
    drop(disp_bc);
    root_bc.sync().await.unwrap();
    assert!(owner.borrow().tree().contains(root_id));
    assert!(!owner.borrow().tree().contains(disp_id));

    // Unexpectedly drop `attached_tok` (before its logical allocation!) -> ONLY `attached_id` fails!
    drop(attached_tok);
    root_bc.sync().await.unwrap();
    assert!(owner.borrow().tree().contains(root_id));
    assert!(!owner.borrow().tree().contains(attached_id));

    root_bc.release().unwrap();
}

#[fuchsia::test]
async fn group_is_alternate_for_persists_when_orphaned() {
    let owner = MockOwner::new(300);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (root_tok, root_server) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(root_server));

    // Create a sibling token under root and a group under root.
    let (sib_tok, sib_srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    root_tok
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(sib_srv),
            ..Default::default()
        })
        .unwrap();
    let (group, group_srv) = create_proxy::<fsysmem2::BufferCollectionTokenGroupMarker>();
    root_tok
        .create_buffer_collection_token_group(
            fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                group_request: Some(group_srv),
                ..Default::default()
            },
        )
        .unwrap();

    // Create two children under group.
    let children_resp = group
        .create_children_sync(&fsysmem2::BufferCollectionTokenGroupCreateChildrenSyncRequest {
            rights_attenuation_masks: Some(vec![zx::Rights::SAME_RIGHTS, zx::Rights::SAME_RIGHTS]),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut children = children_resp.tokens.unwrap().into_iter();
    let child_a = children.next().unwrap().into_proxy();
    let child_b = children.next().unwrap().into_proxy();

    // Cleanly close the group (AllChildrenPresent + Release + drop) so it becomes OrphanedNode.
    group.all_children_present().unwrap();
    group.release().unwrap();
    drop(group);

    // Wait for group channel close to be processed into OrphanedNode.
    child_a.sync().await.unwrap();
    let group_id = owner.borrow().tree().get(root_id).unwrap().child(1);
    assert!(owner.borrow().tree().get(group_id).unwrap().node_state().is_orphaned());
    assert!(owner.borrow().tree().get(group_id).unwrap().is_token_group());

    // `child_a` vs `child_b`: lowest common ancestor is the orphaned group -> is_alternate == true.
    let ref_b = child_b.get_node_ref().await.unwrap().node_ref.unwrap();
    let ref_b_again = child_b.get_node_ref().await.unwrap().node_ref.unwrap();
    assert_eq!(ref_b.koid().unwrap(), ref_b_again.koid().unwrap());
    let alt_ab = child_a
        .is_alternate_for(fsysmem2::NodeIsAlternateForRequest {
            node_ref: Some(ref_b),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alt_ab.is_alternate, Some(true));

    // `child_a` vs `sib_tok` (`da > db`): lowest common ancestor is root token -> false.
    let ref_sib = sib_tok.get_node_ref().await.unwrap().node_ref.unwrap();
    let sib_koid = ref_sib.koid().unwrap();
    let alt_as = child_a
        .is_alternate_for(fsysmem2::NodeIsAlternateForRequest {
            node_ref: Some(ref_sib.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alt_as.is_alternate, Some(false));

    // `sib_tok` vs `child_a` (`db > da`): lowest common ancestor is root token -> false.
    let ref_a = child_a.get_node_ref().await.unwrap().node_ref.unwrap();
    let alt_sa = sib_tok
        .is_alternate_for(fsysmem2::NodeIsAlternateForRequest {
            node_ref: Some(ref_a.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alt_sa.is_alternate, Some(false));

    // Self-comparison (`self_id == other_id`) on a token -> false.
    let alt_aa = child_a
        .is_alternate_for(fsysmem2::NodeIsAlternateForRequest {
            node_ref: Some(ref_a),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(alt_aa.is_alternate, Some(false));

    // Direct `NodeTree::is_alternate_for` checks for self-comparison on a `TokenGroup` (`true`),
    // and direct parent/child pairs for a `TokenGroup` with its child (`true`) and a root token
    // with its child (`false`).
    let sib_id = {
        let o = owner.borrow();
        let tree = o.tree();
        let sib_id = tree.get(root_id).unwrap().child(0);
        let child_a_id = tree.get(group_id).unwrap().child(0);
        assert!(tree.is_alternate_for(group_id, group_id));
        assert!(!tree.is_alternate_for(root_id, root_id));
        assert!(tree.is_alternate_for(group_id, child_a_id));
        assert!(tree.is_alternate_for(child_a_id, group_id));
        assert!(!tree.is_alternate_for(root_id, sib_id));
        assert!(!tree.is_alternate_for(sib_id, root_id));
        assert_eq!(tree.find_by_node_ref_koid(sib_koid), Some(sib_id));
        sib_id
    };

    // Removing a leaf node whose `node_ref` was fetched cleans up `by_node_ref_koid` so
    // `find_by_node_ref_koid()` returns `None` and `is_alternate_for()` returns `NotFound`.
    super::fail_down_from(&owner, sib_id, fsysmem2::Error::Unspecified);
    assert_eq!(owner.borrow().tree().find_by_node_ref_koid(sib_koid), None);
    let err_removed = child_a
        .is_alternate_for(fsysmem2::NodeIsAlternateForRequest {
            node_ref: Some(ref_sib),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err_removed, fsysmem2::Error::NotFound);

    // Foreign event -> `fsysmem2::Error::NotFound`.
    let foreign = zx::Event::create();
    let err = child_a
        .is_alternate_for(fsysmem2::NodeIsAlternateForRequest {
            node_ref: Some(foreign),
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(err, fsysmem2::Error::NotFound);

    child_a.release().unwrap();
    child_b.release().unwrap();
    root_tok.release().unwrap();
}

#[fuchsia::test]
async fn weak_propagation_v1_weak_restriction_and_node_tracking() {
    let owner = MockOwner::new(400);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (root_tok, root_server) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(root_server));

    // Attach node tracking eventpair to root.
    let (track_client, track_server) = zx::EventPair::create();
    root_tok
        .attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
            server_end: Some(track_server),
            ..Default::default()
        })
        .unwrap();

    // Mark root `SetWeakOk(for_child_nodes_also: true)` BEFORE duplicating child, then `SetWeak`
    // on child (leaving root strong so strong_node_count stays 1).
    root_tok
        .set_weak_ok(fsysmem2::NodeSetWeakOkRequest {
            for_child_nodes_also: Some(true),
            ..Default::default()
        })
        .unwrap();
    let (child_tok, child_srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    root_tok
        .duplicate(fsysmem2::BufferCollectionTokenDuplicateRequest {
            rights_attenuation_mask: Some(zx::Rights::SAME_RIGHTS),
            token_request: Some(child_srv),
            ..Default::default()
        })
        .unwrap();
    child_tok.set_weak().unwrap();
    child_tok.sync().await.unwrap();

    let child_id = owner.borrow().tree().get(root_id).unwrap().child(0);
    {
        let o = owner.borrow();
        let child = o.tree().get(child_id).unwrap();
        assert!(child.is_weak());
        assert!(child.is_weak_ok());
        assert!(child.is_weak_ok_from_parent());
        assert_eq!(o.tree().strong_node_count(), 1);
    }

    // Bind `child_tok` as a V1 BufferCollection -> allowed to receive weak VMOs because ancestor
    // V2 node set `for_child_nodes_also = true`!
    #[allow(deprecated)]
    let (v1_bc, v1_bc_srv) = create_proxy::<fsysmem::BufferCollectionMarker>();
    assert!(MockOwner::bind_shared_collection(
        &owner,
        child_tok.into_channel().unwrap().into_zx_channel(),
        CollectionServerEnd::V1(v1_bc_srv),
        None,
    ));
    #[allow(deprecated)]
    {
        let mut c = sysmem_version::default_v1_buffer_collection_constraints();
        c.usage.cpu = fsysmem::CPU_USAGE_READ;
        c.min_buffer_count = 1;
        c.max_buffer_count = 1;
        v1_bc.set_constraints(true, &c).unwrap();
    }
    v1_bc.sync().await.unwrap();

    // Populate a weak VMO + close_weak_asap in MockOwner and deliver allocation result.
    let vmo = zx::Vmo::create(4096).unwrap();
    let (_ep_srv, ep_cli) = zx::EventPair::create();
    owner.borrow_mut().weak_vmo_pool.insert(0, (vmo, ep_cli));
    let info = Rc::new(RefCell::new(fsysmem2::BufferCollectionInfo {
        settings: Some(fsysmem2::SingleBufferSettings {
            buffer_settings: Some(fsysmem2::BufferMemorySettings {
                size_bytes: Some(4096),
                is_physically_contiguous: Some(false),
                is_secure: Some(false),
                coherency_domain: Some(fsysmem2::CoherencyDomain::Cpu),
                heap: Some(sysmem_version::make_heap(
                    bind_fuchsia_sysmem_heap::HEAP_TYPE_SYSTEM_RAM,
                    0,
                )),
                ..Default::default()
            }),
            ..Default::default()
        }),
        buffers: Some(vec![fsysmem2::VmoBuffer {
            vmo: None,
            vmo_usable_start: Some(0),
            ..Default::default()
        }]),
        ..Default::default()
    }));
    on_buffers_allocated(&mut *owner.borrow_mut(), child_id, AllocationResult::Ok(info));

    let (status, v1_info) = v1_bc.wait_for_buffers_allocated().await.unwrap();
    assert_eq!(status, zx::sys::ZX_OK);
    assert_eq!(v1_info.buffer_count, 1);
    let recv_vmo = v1_info.buffers[0].vmo.as_ref().unwrap();
    // Read-only usage => ZX_RIGHT_WRITE must be attenuated!
    let rights = recv_vmo.basic_info().unwrap().rights;
    assert!(rights.contains(zx::Rights::READ));
    assert!(!rights.contains(zx::Rights::WRITE));

    // Release root -> becomes OrphanedNode -> `track_client` MUST NOT be peer-closed yet, and
    // `strong_node_count` hits 0!
    root_tok.release().unwrap();
    drop(root_tok);
    v1_bc.sync().await.unwrap();
    assert_eq!(owner.borrow().strong_zero_calls, 1);
    assert_eq!(
        track_client
            .wait_one(zx::Signals::EVENTPAIR_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
            .to_result(),
        Err(zx::Status::TIMED_OUT)
    );

    // Unexpectedly drop `v1_bc` -> propagates up to root -> removes root -> closes `track_client`!
    drop(v1_bc);
    fasync::OnSignals::new(&track_client, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
    assert_eq!(owner.borrow().root_failed_calls, 1);
}

#[fuchsia::test]
async fn sibling_task_cancelled_synchronously_on_fail_down_from() {
    let owner = MockOwner::new(500);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (tok_a, srv_a) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(srv_a));

    let resp = tok_a
        .duplicate_sync(&fsysmem2::BufferCollectionTokenDuplicateSyncRequest {
            rights_attenuation_masks: Some(vec![zx::Rights::SAME_RIGHTS]),
            ..Default::default()
        })
        .await
        .unwrap();
    let tok_b = resp.tokens.unwrap().into_iter().next().unwrap().into_proxy();
    tok_b.sync().await.unwrap();

    // Drop `tok_a` unexpectedly -> `fail_down_from(root)` cancels `tok_b` immediately with
    // `ZX_ERR_INTERNAL` epitaph.
    drop(tok_a);
    let mut events = tok_b.take_event_stream();
    let ev = events.next().await;
    assert!(matches!(
        ev,
        Some(Err(fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
            ..
        }))
    ));
    assert!(owner.borrow().tree().root().is_none());
}

#[fuchsia::test]
async fn attach_node_tracking_limit_enforced() {
    let owner = MockOwner::new(600);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (tok, srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(srv));

    let mut clients = Vec::with_capacity(MAX_LIFETIME_SERVER_ENDS);
    for _ in 0..MAX_LIFETIME_SERVER_ENDS {
        let (c, s) = zx::EventPair::create();
        tok.attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
            server_end: Some(s),
            ..Default::default()
        })
        .unwrap();
        clients.push(c);
    }
    tok.sync().await.unwrap();

    // 257th call fails with `ZX_ERR_INTERNAL`.
    let (_c, s) = zx::EventPair::create();
    tok.attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
        server_end: Some(s),
        ..Default::default()
    })
    .unwrap();
    let err = tok.sync().await.unwrap_err();
    assert!(matches!(
        err,
        fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
            ..
        }
    ));
}

#[fuchsia::test]
async fn v2_wait_before_set_constraints_and_double_set_constraints_fail() {
    let owner = MockOwner::new(700);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (tok, srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(srv));
    let (bc, bc_srv) = create_proxy::<fsysmem2::BufferCollectionMarker>();
    assert!(MockOwner::bind_shared_collection(
        &owner,
        tok.into_channel().unwrap().into_zx_channel(),
        CollectionServerEnd::V2(bc_srv),
        None,
    ));

    // WaitForAllBuffersAllocated before SetConstraints fails in V2.
    let err = bc.wait_for_all_buffers_allocated().await.unwrap_err();
    assert!(matches!(
        err,
        fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
            ..
        }
    ));

    // Double SetConstraints fails.
    let owner2 = MockOwner::new(701);
    let root2 = owner2.borrow_mut().tree_mut().new_root(None);
    let (tok2, srv2) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner2, root2, TokenServerEnd::V2(srv2));
    let (bc2, bc_srv2) = create_proxy::<fsysmem2::BufferCollectionMarker>();
    assert!(MockOwner::bind_shared_collection(
        &owner2,
        tok2.into_channel().unwrap().into_zx_channel(),
        CollectionServerEnd::V2(bc_srv2),
        None,
    ));
    bc2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest::default()).unwrap();
    bc2.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest::default()).unwrap();
    let err2 = bc2.sync().await.unwrap_err();
    assert!(matches!(
        err2,
        fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
            ..
        }
    ));

    // Group Release before AllChildrenPresent fails.
    let owner3 = MockOwner::new(702);
    let root3 = owner3.borrow_mut().tree_mut().new_root(None);
    let (tok3, srv3) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner3, root3, TokenServerEnd::V2(srv3));
    let (grp, grp_srv) = create_proxy::<fsysmem2::BufferCollectionTokenGroupMarker>();
    tok3.create_buffer_collection_token_group(
        fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
            group_request: Some(grp_srv),
            ..Default::default()
        },
    )
    .unwrap();
    grp.release().unwrap();
    let err3 = grp.sync().await.unwrap_err();
    assert!(matches!(
        err3,
        fidl::Error::ClientChannelClosed {
            epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
            ..
        }
    ));
    drop(tok3);
}

#[fuchsia::test]
async fn set_dispensable_after_release_or_close_fails() {
    {
        let owner = MockOwner::new(703);
        let root = owner.borrow_mut().tree_mut().new_root(None);
        let (tok, srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
        token::create_token(&owner, root, TokenServerEnd::V2(srv));
        tok.release().unwrap();
        tok.set_dispensable().unwrap();
        let mut events = tok.take_event_stream();
        let ev = events.next().await;
        assert!(
            matches!(
                ev,
                Some(Err(fidl::Error::ClientChannelClosed {
                    epitaph: fidl::Epitaph::Explicit(Err(zx::Status::INTERNAL)),
                    ..
                }))
            ),
            "expected ZX_ERR_INTERNAL epitaph for V2 SetDispensable after Release, got {ev:?}"
        );
        assert!(owner.borrow().tree().root().is_none());
    }

    #[allow(deprecated)]
    {
        let owner = MockOwner::new(704);
        let root = owner.borrow_mut().tree_mut().new_root(None);
        let (tok, srv) = create_proxy::<fsysmem::BufferCollectionTokenMarker>();
        token::create_token(&owner, root, TokenServerEnd::V1(srv));
        tok.close().unwrap();
        tok.set_dispensable().unwrap();
        let mut events = tok.take_event_stream();
        let ev = events.next().await;
        assert!(
            matches!(
                ev,
                Some(Err(fidl::Error::ClientChannelClosed {
                    epitaph: fidl::Epitaph::Explicit(Err(zx::Status::BAD_STATE)),
                    ..
                }))
            ),
            "expected ZX_ERR_BAD_STATE epitaph for V1 SetDispensable after Close, got {ev:?}"
        );
        assert!(owner.borrow().tree().root().is_none());
    }
}

#[fuchsia::test]
async fn fail_down_from_closes_sibling_channel_before_attach_node_tracking_eventpair() {
    let owner = MockOwner::new(800);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (root_tok, root_srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(root_srv));

    let resp = root_tok
        .duplicate_sync(&fsysmem2::BufferCollectionTokenDuplicateSyncRequest {
            rights_attenuation_masks: Some(vec![zx::Rights::SAME_RIGHTS]),
            ..Default::default()
        })
        .await
        .unwrap();
    let sib_tok = resp.tokens.unwrap().into_iter().next().unwrap().into_proxy();

    let (track_client, track_server) = zx::EventPair::create();
    sib_tok
        .attach_node_tracking(fsysmem2::NodeAttachNodeTrackingRequest {
            server_end: Some(track_server),
            ..Default::default()
        })
        .unwrap();
    sib_tok.sync().await.unwrap();

    // Unwrap `sib_tok` to its raw `zx::Channel` so no client-side FIDL proxy task polls it.
    let sib_ch = sib_tok.into_channel().unwrap().into_zx_channel();

    // Unexpectedly drop `root_tok`, triggering `fail_down_from(root_id)`.
    drop(root_tok);

    // Wait ONLY on `AttachNodeTracking`'s eventpair (`ZX_EVENTPAIR_PEER_CLOSED`). At the exact
    // instant this signal fires (without yielding another executor tick), `sib_ch` MUST already
    // have `ZX_CHANNEL_PEER_CLOSED` asserted synchronously.
    let sigs =
        fasync::OnSignals::new(&track_client, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
    assert!(sigs.contains(zx::Signals::EVENTPAIR_PEER_CLOSED));
    let ch_sigs = sib_ch
        .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE_PAST)
        .to_result()
        .expect("sibling FIDL channel must already be peer-closed when node tracking closes");
    assert!(ch_sigs.contains(zx::Signals::CHANNEL_PEER_CLOSED));
}

#[fuchsia::test]
async fn remove_leaf_adjusts_which_child_and_is_visible_does_not_panic() {
    let owner = MockOwner::new(900);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (root_tok, root_srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
    token::create_token(&owner, root_id, TokenServerEnd::V2(root_srv));

    let (group, group_srv) = create_proxy::<fsysmem2::BufferCollectionTokenGroupMarker>();
    root_tok
        .create_buffer_collection_token_group(
            fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                group_request: Some(group_srv),
                ..Default::default()
            },
        )
        .unwrap();
    let resp = group
        .create_children_sync(&fsysmem2::BufferCollectionTokenGroupCreateChildrenSyncRequest {
            rights_attenuation_masks: Some(vec![
                zx::Rights::SAME_RIGHTS,
                zx::Rights::SAME_RIGHTS,
                zx::Rights::SAME_RIGHTS,
                zx::Rights::SAME_RIGHTS,
            ]),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut children = resp.tokens.unwrap().into_iter();
    let ch0 = children.next().unwrap().into_proxy();
    let ch1 = children.next().unwrap().into_proxy();
    let ch2 = children.next().unwrap().into_proxy();
    let ch3 = children.next().unwrap().into_proxy();
    ch3.sync().await.unwrap();

    let (group_id, ch0_id, ch1_id, ch2_id, ch3_id) = {
        let mut o = owner.borrow_mut();
        let root_props = o.tree().get(root_id).unwrap();
        assert_eq!(root_props.connected_client_count(), 6);
        let group_id = root_props.child(0);
        let group_props = o.tree().get(group_id).unwrap();
        let ch0_id = group_props.child(0);
        let ch1_id = group_props.child(1);
        let ch2_id = group_props.child(2);
        let ch3_id = group_props.child(3);
        o.tree_mut().get_mut(group_id).unwrap().set_which_child(1);
        assert!(!o.tree().is_visible(ch0_id));
        assert!(o.tree().is_visible(ch1_id));
        assert!(!o.tree().is_visible(ch2_id));
        assert!(!o.tree().is_visible(ch3_id));
        (group_id, ch0_id, ch1_id, ch2_id, ch3_id)
    };

    // Remove a later sibling (`w < pos_u32`): `which_child` stays `Some(1)` and visibility is
    // unchanged.
    let (removed3, _) = owner.borrow_mut().tree_mut().remove_leaf(ch3_id);
    drop(removed3);
    {
        let o = owner.borrow();
        assert_eq!(o.tree().get(group_id).unwrap().which_child(), Some(1));
        assert!(!o.tree().is_visible(ch0_id));
        assert!(o.tree().is_visible(ch1_id));
        assert!(!o.tree().is_visible(ch2_id));
    }

    // Remove an earlier sibling (`w > pos_u32`): `which_child` shifts to `Some(0)` so
    // `is_visible(ch1_id)` stays `true` without out-of-bounds panic.
    let (removed0, _) = owner.borrow_mut().tree_mut().remove_leaf(ch0_id);
    drop(removed0);
    {
        let o = owner.borrow();
        assert_eq!(o.tree().get(group_id).unwrap().which_child(), Some(0));
        assert!(o.tree().is_visible(ch1_id));
        assert!(!o.tree().is_visible(ch2_id));
    }

    // Remove the currently selected child (`w == pos_u32`): `which_child` resets to `None` and the
    // remaining sibling becomes visible.
    let (removed1, _) = owner.borrow_mut().tree_mut().remove_leaf(ch1_id);
    drop(removed1);
    {
        let o = owner.borrow();
        assert_eq!(o.tree().get(group_id).unwrap().which_child(), None);
        assert!(o.tree().is_visible(ch2_id));
    }

    drop(ch0);
    drop(ch1);
    drop(ch2);
    drop(ch3);
    drop(group);
    root_tok.release().unwrap();
}

#[derive(Clone, Copy)]
enum TestProtocolVersion {
    V1,
    V2,
}

#[derive(Clone, Copy)]
enum TokenPreFailure {
    None,
    Sync,
    CloseOrRelease,
}

async fn assert_token_fail_async_epitaph(
    collection_id: u64,
    token_version: TestProtocolVersion,
    collection_version: TestProtocolVersion,
    pre_failure: TokenPreFailure,
    expected_epitaph: zx::Status,
) {
    enum TestTokenProxy {
        #[allow(deprecated)]
        V1(fsysmem::BufferCollectionTokenProxy),
        V2(fsysmem2::BufferCollectionTokenProxy),
    }

    impl TestTokenProxy {
        async fn sync(&self) -> Result<(), fidl::Error> {
            match self {
                #[allow(deprecated)]
                Self::V1(tok) => tok.sync().await,
                Self::V2(tok) => tok.sync().await,
            }
        }

        fn close_or_release(&self) -> Result<(), fidl::Error> {
            match self {
                #[allow(deprecated)]
                Self::V1(tok) => tok.close(),
                Self::V2(tok) => tok.release(),
            }
        }
    }

    fn make_collection_server_end(
        version: TestProtocolVersion,
    ) -> (zx::Channel, CollectionServerEnd) {
        match version {
            #[allow(deprecated)]
            TestProtocolVersion::V1 => {
                let (client, server) = create_endpoints::<fsysmem::BufferCollectionMarker>();
                (client.into_channel(), CollectionServerEnd::V1(server))
            }
            TestProtocolVersion::V2 => {
                let (client, server) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
                (client.into_channel(), CollectionServerEnd::V2(server))
            }
        }
    }

    let owner = MockOwner::new(collection_id);
    let root_id = owner.borrow_mut().tree_mut().new_root(None);
    let (tok, expected_seen_version) = match token_version {
        #[allow(deprecated)]
        TestProtocolVersion::V1 => {
            let (proxy, srv) = create_proxy::<fsysmem::BufferCollectionTokenMarker>();
            token::create_token(&owner, root_id, TokenServerEnd::V1(srv));
            (TestTokenProxy::V1(proxy), ConnectionVersion::Version1)
        }
        TestProtocolVersion::V2 => {
            let (proxy, srv) = create_proxy::<fsysmem2::BufferCollectionTokenMarker>();
            token::create_token(&owner, root_id, TokenServerEnd::V2(srv));
            (TestTokenProxy::V2(proxy), ConnectionVersion::Version2)
        }
    };

    match pre_failure {
        TokenPreFailure::None => {}
        TokenPreFailure::Sync => {
            tok.sync().await.unwrap();
        }
        TokenPreFailure::CloseOrRelease => {
            tok.close_or_release().unwrap();
            while !owner
                .borrow()
                .tree()
                .get(root_id)
                .unwrap()
                .node_state()
                .as_token()
                .unwrap()
                .common
                .is_done
            {
                fasync::yield_now().await;
            }
        }
    }

    let (_bc_client1, bc_srv1) = make_collection_server_end(collection_version);
    let (_bc_client2, bc_srv2) = make_collection_server_end(collection_version);
    {
        let mut o = owner.borrow_mut();
        let token_node =
            o.tree_mut().get_mut(root_id).unwrap().node_state_mut().as_token_mut().unwrap();
        match pre_failure {
            TokenPreFailure::None => {
                assert_eq!(token_node.connection_version(), ConnectionVersion::NoConnection);
                assert!(token_node.set_buffer_collection_request(bc_srv1));
                assert!(!token_node.set_buffer_collection_request(bc_srv2));
            }
            TokenPreFailure::Sync => {
                assert_eq!(token_node.connection_version(), expected_seen_version);
                assert!(token_node.set_buffer_collection_request(bc_srv1));
                assert!(!token_node.set_buffer_collection_request(bc_srv2));
            }
            TokenPreFailure::CloseOrRelease => {
                assert_eq!(token_node.connection_version(), expected_seen_version);
                // Hits the `self.common.is_done` branch on the first call.
                assert!(!token_node.set_buffer_collection_request(bc_srv1));
                drop(bc_srv2);
            }
        }
    }

    let err = tok.sync().await.unwrap_err();
    assert!(
        matches!(
            err,
            fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(status)),
                ..
            } if status == expected_epitaph
        ),
        "expected TokenNode::fail_async to send {expected_epitaph:?}, got {err:?}"
    );
}

#[fuchsia::test]
async fn token_fail_async_sends_internal_epitaph_for_v2_and_bad_state_for_v1() {
    // Same-version cases after `Sync`: V2 normalizes to `ZX_ERR_INTERNAL`, V1 preserves
    // `ZX_ERR_BAD_STATE`.
    assert_token_fail_async_epitaph(
        910,
        TestProtocolVersion::V2,
        TestProtocolVersion::V2,
        TokenPreFailure::Sync,
        zx::Status::INTERNAL,
    )
    .await;
    assert_token_fail_async_epitaph(
        911,
        TestProtocolVersion::V1,
        TestProtocolVersion::V1,
        TokenPreFailure::Sync,
        zx::Status::BAD_STATE,
    )
    .await;

    // Mixed-version cases via `Close`/`Release` (`is_done` branch): `last_seen_version` takes
    // precedence over `CollectionServerEnd`.
    assert_token_fail_async_epitaph(
        912,
        TestProtocolVersion::V1,
        TestProtocolVersion::V2,
        TokenPreFailure::CloseOrRelease,
        zx::Status::BAD_STATE,
    )
    .await;
    assert_token_fail_async_epitaph(
        913,
        TestProtocolVersion::V2,
        TestProtocolVersion::V1,
        TokenPreFailure::CloseOrRelease,
        zx::Status::INTERNAL,
    )
    .await;
}

#[fuchsia::test]
async fn token_fail_async_uses_collection_version_when_token_saw_no_message() {
    // A client can call `Allocator.BindSharedCollection` without ever sending a message on the
    // token channel itself. `fail_async` must then pick the epitaph from the collection server end
    // (V1 preserves `ZX_ERR_BAD_STATE`, V2 normalizes to `ZX_ERR_INTERNAL`).
    assert_token_fail_async_epitaph(
        914,
        TestProtocolVersion::V1,
        TestProtocolVersion::V1,
        TokenPreFailure::None,
        zx::Status::BAD_STATE,
    )
    .await;
    assert_token_fail_async_epitaph(
        915,
        TestProtocolVersion::V2,
        TestProtocolVersion::V2,
        TokenPreFailure::None,
        zx::Status::INTERNAL,
    )
    .await;
}

#[fuchsia::test]
async fn oplock_fidl_ordering_and_missing_field_validation() {
    // 1. BufferCollection: OptInToConstraintsOplock after SetConstraints fails deterministically.
    {
        let owner = MockOwner::new(920);
        let root_id = owner.borrow_mut().tree_mut().new_root(None);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        token::create_token(&owner, root_id, TokenServerEnd::V2(tok_s));
        let (coll_c, coll_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        assert!(MockOwner::bind_shared_collection(
            &owner,
            tok_c.into_channel(),
            CollectionServerEnd::V2(coll_s),
            None,
        ));
        let coll = coll_c.into_proxy();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest::default()).unwrap();
        let (_ep_c, ep_s) = zx::EventPair::create();
        coll.opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
            server_end: Some(ep_s),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.sync().await.is_err());
    }

    // 2. BufferCollection: AttachCachedSubtree after SetConstraints fails deterministically.
    {
        let owner = MockOwner::new(921);
        let root_id = owner.borrow_mut().tree_mut().new_root(None);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        token::create_token(&owner, root_id, TokenServerEnd::V2(tok_s));
        let (coll_c, coll_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        assert!(MockOwner::bind_shared_collection(
            &owner,
            tok_c.into_channel(),
            CollectionServerEnd::V2(coll_s),
            None,
        ));
        let coll = coll_c.into_proxy();
        coll.set_constraints(fsysmem2::BufferCollectionSetConstraintsRequest::default()).unwrap();
        let (op_c, _op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
        coll.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest {
            oplock: Some(op_c),
            ..Default::default()
        })
        .unwrap();
        assert!(coll.sync().await.is_err());
    }

    // 3. BufferCollection: AttachCachedSubtree with missing oplock field fails.
    {
        let owner = MockOwner::new(922);
        let root_id = owner.borrow_mut().tree_mut().new_root(None);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        token::create_token(&owner, root_id, TokenServerEnd::V2(tok_s));
        let (coll_c, coll_s) = create_endpoints::<fsysmem2::BufferCollectionMarker>();
        assert!(MockOwner::bind_shared_collection(
            &owner,
            tok_c.into_channel(),
            CollectionServerEnd::V2(coll_s),
            None,
        ));
        let coll = coll_c.into_proxy();
        coll.attach_cached_subtree(fsysmem2::BufferCollectionAttachCachedSubtreeRequest::default())
            .unwrap();
        assert!(coll.sync().await.is_err());
    }

    // 4. TokenGroup: OptInToConstraintsOplock after AllChildrenPresent fails deterministically.
    {
        let owner = MockOwner::new(923);
        let root_id = owner.borrow_mut().tree_mut().new_root(None);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        token::create_token(&owner, root_id, TokenServerEnd::V2(tok_s));
        let tok = tok_c.into_proxy();
        let (grp_c, grp_s) = create_endpoints::<fsysmem2::BufferCollectionTokenGroupMarker>();
        tok.create_buffer_collection_token_group(
            fsysmem2::BufferCollectionTokenCreateBufferCollectionTokenGroupRequest {
                group_request: Some(grp_s),
                ..Default::default()
            },
        )
        .unwrap();
        tok.sync().await.unwrap();
        let grp = grp_c.into_proxy();
        let (child_c, child_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        grp.create_child(fsysmem2::BufferCollectionTokenGroupCreateChildRequest {
            token_request: Some(child_s),
            ..Default::default()
        })
        .unwrap();
        grp.all_children_present().unwrap();
        grp.sync().await.unwrap();
        let (_ep_c, ep_s) = zx::EventPair::create();
        grp.opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
            server_end: Some(ep_s),
            ..Default::default()
        })
        .unwrap();
        assert!(grp.sync().await.is_err());
        drop(child_c);
    }

    // 5. Token: AttachSpeculativeOplock & OptInToConstraintsOplock after Release or missing fields.
    for case in 0..4 {
        let owner = MockOwner::new(930 + case);
        let root_id = owner.borrow_mut().tree_mut().new_root(None);
        let (tok_c, tok_s) = create_endpoints::<fsysmem2::BufferCollectionTokenMarker>();
        token::create_token(&owner, root_id, TokenServerEnd::V2(tok_s));
        let tok = tok_c.into_proxy();
        match case {
            0 => {
                // Missing oplock_request
                tok.attach_speculative_oplock(
                    fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest::default(),
                )
                .unwrap();
            }
            1 => {
                // AttachSpeculativeOplock after Release
                tok.release().unwrap();
                let (_op_c, op_s) = create_endpoints::<fsysmem2::ConstraintsOplockMarker>();
                tok.attach_speculative_oplock(
                    fsysmem2::BufferCollectionTokenAttachSpeculativeOplockRequest {
                        oplock_request: Some(op_s),
                        ..Default::default()
                    },
                )
                .unwrap();
            }
            2 => {
                // Missing server_end
                tok.opt_in_to_constraints_oplock(
                    fsysmem2::NodeOptInToConstraintsOplockRequest::default(),
                )
                .unwrap();
            }
            _ => {
                // OptInToConstraintsOplock after Release
                tok.release().unwrap();
                let (_ep_c, ep_s) = zx::EventPair::create();
                tok.opt_in_to_constraints_oplock(fsysmem2::NodeOptInToConstraintsOplockRequest {
                    server_end: Some(ep_s),
                    ..Default::default()
                })
                .unwrap();
            }
        }
        assert!(tok.sync().await.is_err(), "case {case} should fail");
    }
}
