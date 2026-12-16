// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{
    BinderProcessFixture, handle_refcount_operation, handle_refcount_operation_done,
    register_binder_object,
};
use crate::binder::BinderDevice;
use crate::objects::{
    BinderObject, BinderObjectFlags, Handle, LocalBinderObject, RefCountActions, TransactionData,
};
use crate::process::{
    ActiveTransaction, BinderProcess, HandleTable, RequestType, TransientTransactionState,
};
use crate::shared_memory::TransactionBuffers;
use crate::thread::{Command, QueuedCommand, RegistrationState};
use assert_matches::assert_matches;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::task::{CurrentTask, EventHandler, ExitStatus, Waiter};
use starnix_core::testing::*;
use starnix_sync::WakeReason;
use starnix_types::ownership::{OwnedRef, Releasable, TempRef};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::auth::Credentials;
use starnix_uapi::errors::Errno;
use starnix_uapi::union::struct_with_union_into_bytes;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    BINDER_TYPE_BINDER, binder_driver_command_protocol_BC_ACQUIRE as BC_ACQUIRE,
    binder_driver_command_protocol_BC_ACQUIRE_DONE as BC_ACQUIRE_DONE,
    binder_driver_command_protocol_BC_DECREFS as BC_DECREFS,
    binder_driver_command_protocol_BC_INCREFS as BC_INCREFS,
    binder_driver_command_protocol_BC_INCREFS_DONE as BC_INCREFS_DONE,
    binder_driver_command_protocol_BC_RELEASE as BC_RELEASE, binder_node_info_for_ref,
    binder_transaction_data, binder_transaction_data__bindgen_ty_1,
    binder_transaction_data__bindgen_ty_2, binder_transaction_data__bindgen_ty_2__bindgen_ty_1,
    binder_transaction_data_sg, binder_uintptr_t, errno, flat_binder_object,
    transaction_flags_TF_ONE_WAY, uapi,
};
use std::collections::BTreeMap;
use std::sync::Arc;

#[fuchsia::test]
fn handle_tests() {
    assert_matches!(Handle::from(0), Handle::ContextManager);
    assert_matches!(Handle::from(1), Handle::Object { index: 0 });
    assert_matches!(Handle::from(2), Handle::Object { index: 1 });
    assert_matches!(Handle::from(99), Handle::Object { index: 98 });
}

#[fuchsia::test]
async fn handle_0_succeeds_when_context_manager_is_set() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let context_manager =
            BinderObject::new_context_manager_marker(&sender.proc, BinderObjectFlags::empty());
        *device.context_manager.lock() = Some(context_manager.clone());
        let (object, owner) =
            device.get_context_manager(&current_task).expect("failed to find handle 0");
        assert_eq!(OwnedRef::as_ptr(&sender.proc), TempRef::as_ptr(&owner));
        assert!(Arc::ptr_eq(&context_manager, &object));
    })
    .await;
}

#[fuchsia::test]
async fn set_context_mgr_enforces_ebusy_and_euid_lock() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let manager = BinderProcessFixture::new_current(current_task, &device);

        device
            .ioctl(
                current_task,
                &manager.proc,
                None,
                uapi::BINDER_SET_CONTEXT_MGR,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect("first BINDER_SET_CONTEXT_MGR");

        match device.ioctl(
            current_task,
            &manager.proc,
            None,
            uapi::BINDER_SET_CONTEXT_MGR,
            UserAddress::NULL.into(),
            Vec::new(),
        ) {
            Err(err) => assert_eq!(err, errno!(EBUSY)),
            Ok(_) => panic!("second SET_CONTEXT_MGR with a live manager succeeded"),
        }

        let other = BinderProcessFixture::new(current_task, &device);
        other.task().set_creds(Credentials::with_ids(1, 1));
        match device.ioctl(
            other.task(),
            &other.proc,
            None,
            uapi::BINDER_SET_CONTEXT_MGR,
            UserAddress::NULL.into(),
            Vec::new(),
        ) {
            Err(err) => assert_eq!(err, errno!(EPERM)),
            Ok(_) => panic!("SET_CONTEXT_MGR from a different euid succeeded"),
        }

        // Same euid may re-register after the previous manager process exits.
        drop(manager);
        let successor = BinderProcessFixture::new_current(current_task, &device);
        device
            .ioctl(
                current_task,
                &successor.proc,
                None,
                uapi::BINDER_SET_CONTEXT_MGR,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect("same euid can re-register after manager exits");
    })
    .await;
}

#[fuchsia::test]
async fn set_context_mgr_ext_retains_unknown_flags() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let manager = BinderProcessFixture::new_current(current_task, &device);
        const UNKNOWN_BITS: u32 = 0x8000_0000;
        let expected_flags =
            UNKNOWN_BITS | uapi::flat_binder_object_flags_FLAT_BINDER_FLAG_ACCEPTS_FDS;
        let obj_bytes = struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: expected_flags,
            cookie: 0,
            __bindgen_anon_1.binder: 0,
        });
        let addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        current_task.write_memory(addr, &obj_bytes).expect("write flat_binder_object");

        device
            .ioctl(
                current_task,
                &manager.proc,
                None,
                uapi::BINDER_SET_CONTEXT_MGR_EXT,
                addr.into(),
                Vec::new(),
            )
            .expect("BINDER_SET_CONTEXT_MGR_EXT");

        let (context_manager, _) =
            device.get_context_manager(current_task).expect("context manager registered");
        assert_eq!(context_manager.flags.bits(), expected_flags);
    })
    .await;
}

#[fuchsia::test]
async fn fail_to_retrieve_non_existing_handle() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        assert!(&sender.proc.lock().handles.get(3).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn handle_is_not_dropped_after_transaction_finishes_if_it_already_existed() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_1 = BinderProcessFixture::new(current_task, &device);
        let proc_2 = BinderProcessFixture::new(current_task, &device);

        let (transaction_ref, guard) = register_binder_object(
            &proc_1.proc,
            UserAddress::from(0xffffffffffffffff),
            UserAddress::from(0x1111111111111111),
        );
        scopeguard::defer! {
            transaction_ref.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
            transaction_ref.apply_deferred_refcounts();
        }

        // Insert the transaction once.
        let _ = proc_2
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        let guard = transaction_ref.inc_strong_checked().expect("inc_strong");
        // Insert the same object.
        let handle = proc_2
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // The object should be present in the handle table until a strong decrement.
        let (retrieved_object, guard) =
            proc_2.proc.lock().handles.get(handle.object_index()).expect("valid object");
        assert!(Arc::ptr_eq(&retrieved_object, &transaction_ref));
        guard.release(&mut RefCountActions::default_released());

        // Drop the transaction reference.
        proc_2
            .proc
            .lock()
            .handles
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_strong");

        // The handle should not have been dropped, as it was already in the table beforehand.
        let (retrieved_object, guard) =
            proc_2.proc.lock().handles.get(handle.object_index()).expect("valid object");
        assert!(Arc::ptr_eq(&retrieved_object, &transaction_ref));
        guard.release(&mut RefCountActions::default_released());
    }).await;
}

#[fuchsia::test]
async fn handle_is_dropped_after_transaction_finishes() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_1 = BinderProcessFixture::new(current_task, &device);
        let proc_2 = BinderProcessFixture::new(current_task, &device);

        let (transaction_ref, guard) = register_binder_object(
            &proc_1.proc,
            UserAddress::from(0xffffffffffffffff),
            UserAddress::from(0x1111111111111111),
        );
        scopeguard::defer! {
            transaction_ref.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
            transaction_ref.apply_deferred_refcounts();
        }

        // Transactions always take a strong reference to binder objects.
        let handle = proc_2
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // The object should be present in the handle table until a strong decrement.
        let (retrieved_object, guard) =
            proc_2.proc.lock().handles.get(handle.object_index()).expect("valid object");
        assert!(Arc::ptr_eq(&retrieved_object, &transaction_ref));
        guard.release(&mut RefCountActions::default_released());

        // Drop the transaction reference.
        proc_2
            .proc
            .lock()
            .handles
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_strong");

        // The handle should now have been dropped.
        assert!(proc_2.proc.lock().handles.get(handle.object_index()).is_none());
    }).await;
}

#[fuchsia::test]
async fn handle_is_dropped_after_last_weak_ref_released() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_1 = BinderProcessFixture::new(current_task, &device);
        let proc_2 = BinderProcessFixture::new(current_task, &device);

        let (transaction_ref, guard) = register_binder_object(
            &proc_1.proc,
            UserAddress::from(0xffffffffffffffff),
            UserAddress::from(0x1111111111111111),
        );

        // Keep guard to simulate another process keeping a reference.
        let other_process_guard = transaction_ref.inc_strong_checked();

        scopeguard::defer! {
            // Other process releases the object.
            other_process_guard.release(&mut RefCountActions::default_released());
            // Ack the initial acquire.
            transaction_ref.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
            transaction_ref.apply_deferred_refcounts();
        }

        // The handle starts with a strong ref.
        let handle = proc_2
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Acquire a weak reference.
        proc_2
            .proc
            .lock()
            .handles
            .inc_weak(handle.object_index(), &mut RefCountActions::default_released())
            .expect("inc_weak");

        // The object should be present in the handle table.
        let (retrieved_object, guard) =
            proc_2.proc.lock().handles.get(handle.object_index()).expect("valid object");
        assert!(Arc::ptr_eq(&retrieved_object, &transaction_ref));
        guard.release(&mut RefCountActions::default_released());

        // Drop the strong reference. The handle should still be present as there is an outstanding
        // weak reference.
        proc_2
            .proc
            .lock()
            .handles
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_strong");
        let (retrieved_object, guard) =
            proc_2.proc.lock().handles.get(handle.object_index()).expect("valid object");
        assert!(Arc::ptr_eq(&retrieved_object, &transaction_ref));
        guard.release(&mut RefCountActions::default_released());

        // Drop the weak reference. The handle should now be gone, even though the underlying object
        // is still alive (another process could have references to it).
        proc_2
            .proc
            .lock()
            .handles
            .dec_weak(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_weak");
        assert!(
            proc_2.proc.lock().handles.get(handle.object_index()).is_none(),
            "handle should be dropped"
        );
    }).await;
}

#[fuchsia::test]
async fn binder_object_enqueues_release_command_when_dropped() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new(current_task, &device);

        const LOCAL_BINDER_OBJECT: LocalBinderObject = LocalBinderObject {
            weak_ref_addr: UserAddress::const_from(0x0000000000000010),
            strong_ref_addr: UserAddress::const_from(0x0000000000000100),
        };

        let (object, guard) = register_binder_object(
            &proc.proc,
            LOCAL_BINDER_OBJECT.weak_ref_addr,
            LOCAL_BINDER_OBJECT.strong_ref_addr,
        );

        let mut actions = RefCountActions::default();
        object.ack_acquire(&mut actions).expect("ack_acquire");
        guard.release(&mut actions);
        actions.release(());

        assert_matches!(
            &proc.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::ReleaseRef(LOCAL_BINDER_OBJECT), .. })
        );
    })
    .await;
}

#[fuchsia::test]
async fn handle_table_refs() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new(current_task, &device);

        let (object, guard) = register_binder_object(
            &proc.proc,
            UserAddress::from(0x0000000000000010),
            UserAddress::from(0x0000000000000100),
        );

        // Simulate another process keeping a strong reference.
        let other_process_guard = object.inc_strong_checked();

        let mut handle_table = HandleTable::default();

        // Starts with one strong reference.
        let handle =
            handle_table.insert_for_transaction(guard, &mut RefCountActions::default_released());

        handle_table
            .inc_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("inc_strong 1");
        handle_table
            .inc_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("inc_strong 2");
        handle_table
            .inc_weak(handle.object_index(), &mut RefCountActions::default_released())
            .expect("inc_weak 0");
        handle_table
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_strong 2");
        handle_table
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_strong 1");

        // Remove the initial strong reference.
        handle_table
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_strong 0");

        // Removing more strong references should fail.
        handle_table
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect_err("dec_strong -1");

        // The object should still take up an entry in the handle table, as there is 1 weak
        // reference and it is maintained alive by another process.
        let (_, guard) = handle_table.get(handle.object_index()).expect("object still exists");
        guard.release(&mut RefCountActions::default_released());

        // Simulate another process droppping its reference.
        other_process_guard.release(&mut RefCountActions::default_released());
        object.apply_deferred_refcounts();
        // Ack the initial acquire.
        object.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
        // Ack the subsequent incref from the test.
        object.ack_incref(&mut RefCountActions::default_released()).expect("ack_incref");

        // Our weak reference won't keep the object alive.
        assert!(handle_table.get(handle.object_index()).is_none(), "object should be dead");

        // Remove from our table.
        handle_table
            .dec_weak(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_weak 0");
        object.apply_deferred_refcounts();

        // Another removal attempt will prove the handle has been removed.
        handle_table
            .dec_weak(handle.object_index(), &mut RefCountActions::default_released())
            .expect_err("handle should no longer exist");
    })
    .await;
}

#[fuchsia::test]
async fn decrementing_refs_on_dead_binder_succeeds() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        // Register an object with the owner.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(
                &owner.thread,
                LocalBinderObject {
                    weak_ref_addr: UserAddress::from(0x0000000000000001),
                    strong_ref_addr: UserAddress::from(0x0000000000000002),
                },
                BinderObjectFlags::empty(),
            )
            .expect("find_or_register_object");

        // Keep a weak reference to the object.
        let weak_object = Arc::downgrade(&guard.binder_object);

        // Insert a handle to the object in the client. This also retains a strong reference.
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Grab a weak reference.
        client
            .proc
            .lock()
            .handles
            .inc_weak(handle.object_index(), &mut RefCountActions::default_released())
            .expect("inc_weak");

        // Now the owner process dies.
        std::mem::drop(owner);

        // Confirm that the object is considered dead. The representation is still alive, but the
        // owner is dead.
        let (object, guard) = client
            .proc
            .lock()
            .handles
            .get(handle.object_index())
            .expect("expected handle not present");
        guard.release(&mut RefCountActions::default_released());
        assert!(object.owner.upgrade().is_none(), "owner should be dead");
        std::mem::drop(object);

        // Decrement the weak reference. This should prove that the handle is still occupied.
        client
            .proc
            .lock()
            .handles
            .dec_weak(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_weak");

        // Decrement the last strong reference.
        client
            .proc
            .lock()
            .handles
            .dec_strong(handle.object_index(), &mut RefCountActions::default_released())
            .expect("dec_strong");

        // Confirm that now the handle has been removed from the table.
        assert!(
            client.proc.lock().handles.get(handle.object_index()).is_none(),
            "handle should have been dropped"
        );

        // Now the binder object representation should also be gone.
        assert!(weak_object.upgrade().is_none(), "object should be dead");
    })
    .await;
}

#[fuchsia::test]
async fn binder_object_multiple_registration() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);

        let local = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x1),
            strong_ref_addr: UserAddress::from(0x2),
        };

        // Register the object once.
        let _guard1 = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local, BinderObjectFlags::empty())
            .expect("find_or_register_object");

        // Register the same object again. This will find the existing object
        // and call `inc_strong_unchecked`, which triggered the deadlock.
        let _guard2 = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local, BinderObjectFlags::empty())
            .expect("find_or_register_object");
    })
    .await;
}

#[fuchsia::test]
async fn handle_thread_read_lazy_refcount_cancellation() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let local_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };

        // 1. Owner registers object.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local_obj, BinderObjectFlags::empty())
            .expect("find_or_register_object");

        // Client receives handle for transaction.
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Verify AcquireRef is in owner.thread command queue.
        assert_matches!(
            owner.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::AcquireRef(o), .. }) if *o == local_obj
        );

        // 2. Client drops its strong reference before owner reads AcquireRef.
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_RELEASE,
            handle,
        )
        .unwrap();

        // Enqueue a subsequent command (TransactionComplete) so handle_thread_read has work
        // to return after discarding the cancelled AcquireRef.
        owner.thread.lock().command_queue.push_back(Command::TransactionComplete.into());

        // 3. Owner calls handle_thread_read.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let context = owner.context(current_task);
        let bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("thread read succeeds");

        // Verify that the command read by userspace is BR_TRANSACTION_COMPLETE (4 bytes),
        // NOT BR_ACQUIRE! The transient AcquireRef was discarded.
        assert_eq!(bytes_read, std::mem::size_of::<starnix_uapi::binder_driver_return_protocol>());
        let return_proto: starnix_uapi::binder_driver_return_protocol =
            current_task.read_object(read_buffer_addr.into()).unwrap();
        assert_eq!(
            return_proto,
            starnix_uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE
        );

        // Verify that the object was removed from owner's object table.
        assert!(owner.proc.lock().objects.get(&local_obj.weak_ref_addr).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn handle_thread_read_lazy_inc_ref_cancellation_delivers_pending_release() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let local_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };

        // 1. Owner registers object.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local_obj, BinderObjectFlags::empty())
            .expect("find_or_register_object");

        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // 2. Owner reads AcquireRef and acknowledges it.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let context = owner.context(current_task);
        let _bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("thread read succeeds");
        let return_proto: starnix_uapi::binder_driver_return_protocol =
            current_task.read_object(read_buffer_addr.into()).unwrap();
        assert_eq!(return_proto, starnix_uapi::binder_driver_return_protocol_BR_ACQUIRE);
        handle_refcount_operation_done(
            &owner.proc,
            starnix_uapi::binder_driver_command_protocol_BC_ACQUIRE_DONE,
            local_obj,
        )
        .unwrap();

        // 3. Client acquires weak ref (like BpBinder does).
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS,
            handle,
        )
        .unwrap();

        // 4. Client drops both strong ref and weak ref.
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_RELEASE,
            handle,
        )
        .unwrap();
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_DECREFS,
            handle,
        )
        .unwrap();

        // 5. Owner reads next command:
        // IncRef was transient (weak_count dropped to 0 before IncRef was read).
        // But strong_count had HasRef(0) waiting for weak_count to finish waiting ack!
        // When IncRef is cancelled, strong_count must deliver BR_RELEASE!
        let _bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("thread read succeeds");
        let return_proto: starnix_uapi::binder_driver_return_protocol =
            current_task.read_object(read_buffer_addr.into()).unwrap();
        assert_eq!(return_proto, starnix_uapi::binder_driver_return_protocol_BR_RELEASE);

        // Verify object is now completely cleaned up.
        assert!(owner.proc.lock().objects.get(&local_obj.weak_ref_addr).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn handle_thread_read_lazy_refcount_cancellation_race_with_deferred_inc_weak() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let local_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };

        // 1. Owner registers object.
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local_obj, BinderObjectFlags::empty())
            .expect("find_or_register_object");

        // Client receives handle for transaction. AcquireRef is enqueued for owner.
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // 2. Client drops its strong reference before owner reads AcquireRef.
        // strong_count becomes WaitingAck(0).
        let obj = owner.proc.lock().objects.get(&local_obj.weak_ref_addr).cloned().unwrap();
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_RELEASE,
            handle,
        )
        .unwrap();

        // Client acquires a weak reference, simulating the race where inc_deferred() has
        // occurred (weak_count is NoRef(1)) while apply_deferred_refcounts has not yet run.
        let mut deferred_actions = RefCountActions::default();
        let weak_guard = obj.inc_weak(&mut deferred_actions);

        // 3. Owner calls handle_thread_read.
        // AcquireRef is cancelled. But weak_count was NoRef(1)!
        // With the fix:
        // - weak_count.apply_deferred_inc() transitions weak_count to WaitingAck(1)
        //   and unblocks IncRef.
        // - The object is NOT removed from owner's object table.
        // - IncRef is returned to userspace (BR_INCREFS).
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let context = owner.context(current_task);
        let bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("thread read succeeds");

        assert_eq!(
            bytes_read,
            std::mem::size_of::<starnix_uapi::binder_driver_return_protocol>()
                + std::mem::size_of::<starnix_uapi::binder_ptr_cookie>()
        );
        let return_proto: starnix_uapi::binder_driver_return_protocol =
            current_task.read_object(read_buffer_addr.into()).unwrap();
        assert_eq!(return_proto, starnix_uapi::binder_driver_return_protocol_BR_INCREFS);

        // Object is still in owner's object table because it has an active weak ref!
        assert!(owner.proc.lock().objects.get(&local_obj.weak_ref_addr).is_some());

        // 4. Deferred actions from inc_weak can safely run without double-enqueueing IncRef.
        deferred_actions.release(());

        // 5. Owner acknowledges INCREFS.
        handle_refcount_operation_done(
            &owner.proc,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS_DONE,
            local_obj,
        )
        .unwrap();

        // 6. Drop the weak guard. Now weak_count drops to 0, and the object is cleaned up.
        let mut drop_actions = RefCountActions::default();
        weak_guard.release(&mut drop_actions);
        drop_actions.release(());

        // Verify owner reads BR_DECREFS and object is cleaned up.
        let _bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("thread read succeeds");
        let return_proto: starnix_uapi::binder_driver_return_protocol =
            current_task.read_object(read_buffer_addr.into()).unwrap();
        assert_eq!(return_proto, starnix_uapi::binder_driver_return_protocol_BR_DECREFS);

        assert!(owner.proc.lock().objects.get(&local_obj.weak_ref_addr).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn handle_thread_read_lazy_acquire_ref_cancellation_delivers_pending_decref() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let local_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };

        // 1. Owner registers object (AcquireRef queued on owner.thread).
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local_obj, BinderObjectFlags::empty())
            .expect("find_or_register_object");

        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // 2. Client acquires a weak ref (IncRef queued on owner.proc) and owner acknowledges
        // BC_INCREFS_DONE (so weak_count is HasRef(1), while strong_count is still WaitingAck).
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS,
            handle,
        )
        .unwrap();
        assert_matches!(
            owner.proc.lock().command_queue.pop_front(),
            Some(QueuedCommand { command: Command::IncRef(o), .. }) if o == local_obj
        );
        handle_refcount_operation_done(
            &owner.proc,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS_DONE,
            local_obj,
        )
        .unwrap();

        // 3. Client drops both strong ref and weak ref before owner reads AcquireRef.
        // strong_count becomes WaitingAck(0), and weak_count becomes HasRef(0) (deferring
        // DecRef until strong_count finishes waiting for ack).
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_RELEASE,
            handle,
        )
        .unwrap();
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_DECREFS,
            handle,
        )
        .unwrap();

        // 4. Owner calls handle_thread_read:
        // AcquireRef is lazily cancelled, which unblocks weak_count's deferred DecRef and
        // writes BR_DECREFS directly to the read buffer.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let context = owner.context(current_task);
        let _bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("thread read succeeds");
        let return_proto: starnix_uapi::binder_driver_return_protocol =
            current_task.read_object(read_buffer_addr.into()).unwrap();
        assert_eq!(return_proto, starnix_uapi::binder_driver_return_protocol_BR_DECREFS);

        // Verify object is now completely cleaned up.
        assert!(owner.proc.lock().objects.get(&local_obj.weak_ref_addr).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn handle_thread_read_lazy_sequential_acquire_and_inc_ref_cancellation() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let local_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };

        // 1. Owner registers object (AcquireRef queued on owner.thread).
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local_obj, BinderObjectFlags::empty())
            .expect("find_or_register_object");

        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // 2. Client acquires weak ref (IncRef queued on owner.proc).
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS,
            handle,
        )
        .unwrap();

        // 3. Client drops both strong ref and weak ref before owner reads either command.
        // Both strong_count and weak_count are now WaitingAck(0).
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_RELEASE,
            handle,
        )
        .unwrap();
        handle_refcount_operation(
            &client.proc,
            starnix_uapi::binder_driver_command_protocol_BC_DECREFS,
            handle,
        )
        .unwrap();

        // Enqueue TransactionComplete after IncRef on the process command queue.
        owner.proc.lock().command_queue.push_back(Command::TransactionComplete.into());

        // 4. Owner calls handle_thread_read once:
        // The loop sequentially cancels AcquireRef (from thread queue) and IncRef (from
        // process queue), removes the object from owner's object table, and returns
        // BR_TRANSACTION_COMPLETE in a single call.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let context = owner.context(current_task);
        let bytes_read = device
            .handle_thread_read(
                &context,
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("thread read succeeds");

        assert_eq!(bytes_read, std::mem::size_of::<starnix_uapi::binder_driver_return_protocol>());
        let return_proto: starnix_uapi::binder_driver_return_protocol =
            current_task.read_object(read_buffer_addr.into()).unwrap();
        assert_eq!(
            return_proto,
            starnix_uapi::binder_driver_return_protocol_BR_TRANSACTION_COMPLETE
        );

        assert!(owner.proc.lock().objects.get(&local_obj.weak_ref_addr).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn ref_count_actions_deduplication_and_release() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new_current(current_task, &device);

        // 1-element inline path: releasing a single object disarms DropGuard and enqueues
        // ReleaseRef.
        let (obj_single, guard_single) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x10),
            UserAddress::const_from(0x11),
        );
        obj_single.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
        let mut actions_1 = RefCountActions::default();
        guard_single.release(&mut actions_1);
        actions_1.release(());
        assert!(proc.proc.lock().find_object(&obj_single.local).is_none());

        // 2-element inline path: releasing two distinct objects stays inline without spilling.
        let (obj_a, guard_a) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x20),
            UserAddress::const_from(0x21),
        );
        let (obj_b, guard_b) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x30),
            UserAddress::const_from(0x31),
        );
        obj_a.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire a");
        obj_b.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire b");
        proc.proc.lock().command_queue.clear();
        let mut actions_2 = RefCountActions::default();
        guard_a.release(&mut actions_2);
        guard_b.release(&mut actions_2);
        actions_2.release(());
        assert!(proc.proc.lock().find_object(&obj_a.local).is_none());
        assert!(proc.proc.lock().find_object(&obj_b.local).is_none());
        let release_cmds_2 = proc
            .proc
            .lock()
            .command_queue
            .iter()
            .filter(|q| matches!(q.command, Command::ReleaseRef(_)))
            .count();
        assert_eq!(release_cmds_2, 2, "both objects in 2-element inline path must be released");

        // 3-element spilled path with non-adjacent duplicate pattern (A, B, A).
        let (obj_3a, guard_3a) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x40),
            UserAddress::const_from(0x41),
        );
        let (obj_3b, guard_3b) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x50),
            UserAddress::const_from(0x51),
        );
        obj_3b.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire 3b");
        proc.proc.lock().command_queue.clear();
        let mut actions_3 = RefCountActions::default();
        obj_3a.ack_acquire(&mut actions_3).expect("ack_acquire 3a");
        guard_3b.release(&mut actions_3);
        guard_3a.release(&mut actions_3);
        actions_3.release(());
        assert!(proc.proc.lock().find_object(&obj_3a.local).is_none());
        assert!(proc.proc.lock().find_object(&obj_3b.local).is_none());
        let release_cmds_3 = proc
            .proc
            .lock()
            .command_queue
            .iter()
            .filter(|q| matches!(q.command, Command::ReleaseRef(_)))
            .count();
        assert_eq!(release_cmds_3, 2, "each object in A, B, A must be applied once");

        // Spilled path with non-adjacent duplicates across 12 distinct objects.
        let mut guards = Vec::new();
        let mut actions_many = RefCountActions::default();
        for i in 0..12u64 {
            let base = 0x100 + i * 0x10;
            let (obj, guard) = register_binder_object(
                &proc.proc,
                UserAddress::const_from(base),
                UserAddress::const_from(base + 1),
            );
            obj.ack_acquire(&mut actions_many).expect("ack_acquire");
            guards.push(guard);
        }
        for guard in guards {
            guard.release(&mut actions_many);
        }
        proc.proc.lock().command_queue.clear();
        actions_many.release(());
        let release_cmds_many = proc
            .proc
            .lock()
            .command_queue
            .iter()
            .filter(|q| matches!(q.command, Command::ReleaseRef(_)))
            .count();
        assert_eq!(release_cmds_many, 12, "all 12 deduplicated objects must be released once");

        // Verify that flushing multiple non-terminal refcount commands when multiple threads
        // are available dispatches the entire batch to a single available thread instead of
        // scattering commands across multiple idle threads.
        let aux_task = current_task.clone_task_for_test(
            (starnix_uapi::CLONE_VM
                | starnix_uapi::CLONE_FS
                | starnix_uapi::CLONE_FILES
                | starnix_uapi::CLONE_SIGHAND
                | starnix_uapi::CLONE_THREAD) as u64,
            None,
        );
        let aux_thread = proc.proc.find_or_register_thread(&aux_task).expect("register aux_thread");
        {
            let mut proc_state = proc.proc.lock();
            proc_state.max_thread_count = 4;
            proc.thread.lock().registration = RegistrationState::Main;
            aux_thread
                .lock()
                .handle_looper_registration(&mut proc_state, RegistrationState::Auxiliary)
                .expect("register auxiliary looper");
        }
        proc.proc.lock().command_queue.clear();
        proc.thread.lock().command_queue.commands.clear();
        aux_thread.lock().command_queue.commands.clear();

        // Empty `push_back_batch` must not notify `command_event` or `POLLIN` waiters.
        let empty_poll_waiter = Waiter::new();
        let _empty_poll_canceler = proc.thread.lock().command_queue.wait_async_fd_events(
            &empty_poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );
        let empty_wait_guard = proc.thread.lock().begin_wait();
        proc.thread.lock().command_queue.push_back_batch(std::iter::empty());
        assert_eq!(
            empty_wait_guard.block_until(None, zx::MonotonicInstant::ZERO),
            Err(WakeReason::DeadlineExpired)
        );
        assert_eq!(
            empty_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );
        while proc.proc.available_threads.pop().is_some() {}
        let _ = proc.thread.lock().is_available();

        let poll_waiter_main = Waiter::new();
        let _poll_canceler_main = proc.thread.lock().command_queue.wait_async_fd_events(
            &poll_waiter_main,
            FdEvents::POLLIN,
            EventHandler::None,
        );
        let poll_waiter_aux = Waiter::new();
        let _poll_canceler_aux = aux_thread.lock().command_queue.wait_async_fd_events(
            &poll_waiter_aux,
            FdEvents::POLLIN,
            EventHandler::None,
        );
        let poll_waiter_proc = Waiter::new();
        let _poll_canceler_proc = proc.proc.process_waiters.wait_async_fd_events(
            &poll_waiter_proc,
            FdEvents::POLLIN,
            EventHandler::None,
        );

        let wait_guard_aux = aux_thread.lock().begin_wait();
        let wait_guard_main = proc.thread.lock().begin_wait();
        assert!(proc.thread.lock().is_available());
        assert!(aux_thread.lock().is_available());

        let (obj_batch_1, guard_batch_1) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x300),
            UserAddress::const_from(0x301),
        );
        let (obj_batch_2, guard_batch_2) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x310),
            UserAddress::const_from(0x311),
        );
        obj_batch_1.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire 1");
        obj_batch_2.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire 2");

        let mut batch_actions = RefCountActions::default();
        guard_batch_1.release(&mut batch_actions);
        guard_batch_2.release(&mut batch_actions);
        batch_actions.release(());

        // `proc.thread` entered `available_threads` most recently, so it sits at the top of
        // the stack and must receive the entire batch and be the sole worker thread woken via
        // `EventWaitGuard` and `POLLIN`.
        assert_eq!(proc.thread.lock().command_queue.len(), 2);
        assert_eq!(aux_thread.lock().command_queue.len(), 0);
        assert!(proc.proc.lock().command_queue.is_empty());
        assert!(!proc.proc.available_threads.is_empty());

        assert_eq!(wait_guard_main.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));

        // Reading on `proc.thread` must serialize both `BR_RELEASE` commands in a single pass
        // without `should_request_thread_locked` emitting `BR_SPAWN_LOOPER` while `aux_thread`
        // remains in `available_threads`.
        let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let bytes_read = device
            .handle_thread_read(
                &proc.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("handle_thread_read batched releases");
        let entry_size = std::mem::size_of::<uapi::binder_driver_return_protocol>()
            + std::mem::size_of::<uapi::binder_ptr_cookie>();
        assert_eq!(bytes_read, 2 * entry_size);
        assert!(!proc.proc.lock().thread_requested);
        assert!(proc.thread.lock().command_queue.is_empty());
        assert!(!proc.proc.available_threads.is_empty());

        let mut released_ptrs = Vec::new();
        for idx in 0..2usize {
            let cmd_addr = (read_buffer_addr + idx * entry_size).unwrap();
            let cmd: u32 =
                current_task.read_object(UserRef::new(cmd_addr)).expect("read BR_RELEASE code");
            assert_eq!(cmd, uapi::binder_driver_return_protocol_BR_RELEASE);
            let payload_addr =
                (cmd_addr + std::mem::size_of::<uapi::binder_driver_return_protocol>()).unwrap();
            let ptr_cookie: uapi::binder_ptr_cookie = current_task
                .read_object(UserRef::new(payload_addr))
                .expect("read binder_ptr_cookie");
            released_ptrs.push((ptr_cookie.ptr, ptr_cookie.cookie));
        }
        released_ptrs.sort_unstable();
        assert_eq!(released_ptrs, vec![(0x300, 0x301), (0x310, 0x311)]);

        assert_eq!(
            wait_guard_aux.block_until(None, zx::MonotonicInstant::ZERO),
            Err(WakeReason::DeadlineExpired)
        );
        assert_eq!(poll_waiter_main.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
        assert_eq!(
            poll_waiter_main.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );
        assert_eq!(
            poll_waiter_aux.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );
        assert_eq!(
            poll_waiter_proc.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );

        aux_thread.release(current_task.kernel());
        proc.proc.unregister_thread(current_task.kernel(), &aux_task.tid);
        aux_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn ref_count_actions_release_empty_commands_preserves_waiters_and_available_threads() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new(current_task, &device);
        proc.thread.lock().registration = RegistrationState::Main;

        // Prepare two objects for the idle-worker sub-case:
        // - `obj_idle_ack`: `ack_acquire` while `guard_idle_ack` is still held.
        // - `obj_idle_wait`: releasing `guard_idle_wait` while `weak_count` is `WaitingAck(1)`.
        let (obj_idle_ack, guard_idle_ack) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x450),
            UserAddress::const_from(0x451),
        );
        let (obj_idle_wait, guard_idle_wait) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x460),
            UserAddress::const_from(0x461),
        );
        obj_idle_wait
            .ack_acquire(&mut RefCountActions::default_released())
            .expect("ack_acquire idle_wait");
        let mut setup_weak_actions = RefCountActions::default();
        let weak_guard_idle_wait = obj_idle_wait.inc_weak(&mut setup_weak_actions);
        setup_weak_actions.release(());

        proc.proc.lock().command_queue.clear();
        proc.thread.lock().command_queue.commands.clear();

        // Sub-case 1: An idle worker is sleeping in `available_threads`. Flushing a live owner
        // group that emits zero commands must return early without popping/orphaning the idle
        // worker or firing `POLLIN` wakeups.
        let thread_poll_waiter = Waiter::new();
        let _thread_poll_canceler = proc.thread.lock().command_queue.wait_async_fd_events(
            &thread_poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );
        let process_poll_waiter = Waiter::new();
        let _process_poll_canceler = proc.proc.process_waiters.wait_async_fd_events(
            &process_poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );
        let wait_guard = proc.thread.lock().begin_wait();
        assert!(!proc.proc.available_threads.is_empty());
        assert!(proc.thread.lock().is_available());

        let mut idle_ack_actions = RefCountActions::default();
        obj_idle_ack.ack_acquire(&mut idle_ack_actions).expect("ack_acquire idle_ack");
        idle_ack_actions.release(());

        assert!(!proc.proc.available_threads.is_empty());
        assert!(proc.thread.lock().is_available());

        let mut idle_release_actions = RefCountActions::default();
        guard_idle_wait.release(&mut idle_release_actions);
        idle_release_actions.release(());

        assert!(!proc.proc.available_threads.is_empty());
        assert!(proc.thread.lock().is_available());
        assert!(proc.thread.lock().command_queue.is_empty());
        assert!(proc.proc.lock().command_queue.is_empty());
        assert_eq!(
            wait_guard.block_until(None, zx::MonotonicInstant::ZERO),
            Err(WakeReason::DeadlineExpired)
        );
        assert_eq!(
            thread_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );
        assert_eq!(
            process_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );

        // Transition to an empty `available_threads` list.
        proc.proc.available_threads.remove(&proc.thread.weak_self);
        assert!(!proc.thread.lock().is_available());
        assert!(proc.proc.available_threads.is_empty());

        // Sub-case 2: `available_threads` is empty with a `POLLIN` waiter registered on
        // `process_waiters`. Flushing a live owner group that emits zero commands must not
        // fire a spurious `POLLIN` wakeup on `process_waiters`.
        let (obj_empty_ack, guard_empty_ack) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x470),
            UserAddress::const_from(0x471),
        );
        let (obj_empty_wait, guard_empty_wait) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x480),
            UserAddress::const_from(0x481),
        );
        obj_empty_wait
            .ack_acquire(&mut RefCountActions::default_released())
            .expect("ack_acquire empty_wait");
        let mut setup_weak_actions_2 = RefCountActions::default();
        let weak_guard_empty_wait = obj_empty_wait.inc_weak(&mut setup_weak_actions_2);
        setup_weak_actions_2.release(());
        proc.proc.lock().command_queue.clear();
        assert!(proc.proc.available_threads.is_empty());

        let empty_avail_poll_waiter = Waiter::new();
        let _empty_avail_poll_canceler = proc.proc.process_waiters.wait_async_fd_events(
            &empty_avail_poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );

        let mut empty_ack_actions = RefCountActions::default();
        obj_empty_ack.ack_acquire(&mut empty_ack_actions).expect("ack_acquire empty_ack");
        empty_ack_actions.release(());

        assert!(proc.proc.lock().command_queue.is_empty());
        assert_eq!(
            empty_avail_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );

        let mut empty_release_actions = RefCountActions::default();
        guard_empty_wait.release(&mut empty_release_actions);
        empty_release_actions.release(());

        assert!(proc.proc.lock().command_queue.is_empty());
        assert_eq!(
            empty_avail_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );

        // Cleanly release remaining guards so all objects are forgotten before teardown.
        let mut cleanup_actions = RefCountActions::default();
        guard_idle_ack.release(&mut cleanup_actions);
        obj_idle_wait.ack_incref(&mut cleanup_actions).expect("ack_incref idle_wait");
        weak_guard_idle_wait.release(&mut cleanup_actions);
        guard_empty_ack.release(&mut cleanup_actions);
        obj_empty_wait.ack_incref(&mut cleanup_actions).expect("ack_incref empty_wait");
        weak_guard_empty_wait.release(&mut cleanup_actions);
        cleanup_actions.release(());
        assert!(proc.proc.lock().objects.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn ref_count_actions_release_skips_interleaved_dead_owner() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let mut owners = [
            BinderProcessFixture::new(current_task, &device),
            BinderProcessFixture::new(current_task, &device),
            BinderProcessFixture::new(current_task, &device),
        ];
        // Sort by `owner.as_ptr()` so `owner_mid` is guaranteed to sit strictly between
        // `owner_low` and `owner_high` when `RefCountActions::release` sorts and chunks.
        owners.sort_by_key(|fixture| fixture.proc.weak_self.as_ptr() as usize);
        let [owner_low, owner_mid, owner_high] = owners;
        assert!(
            (owner_low.proc.weak_self.as_ptr() as usize)
                < (owner_mid.proc.weak_self.as_ptr() as usize)
        );
        assert!(
            (owner_mid.proc.weak_self.as_ptr() as usize)
                < (owner_high.proc.weak_self.as_ptr() as usize)
        );

        let (low_obj_1, low_guard_1) = register_binder_object(
            &owner_low.proc,
            UserAddress::const_from(0x100),
            UserAddress::const_from(0x101),
        );
        let (low_obj_2, low_guard_2) = register_binder_object(
            &owner_low.proc,
            UserAddress::const_from(0x110),
            UserAddress::const_from(0x111),
        );
        let (mid_obj_1, mid_guard_1) = register_binder_object(
            &owner_mid.proc,
            UserAddress::const_from(0x200),
            UserAddress::const_from(0x201),
        );
        let (mid_obj_2, mid_guard_2) = register_binder_object(
            &owner_mid.proc,
            UserAddress::const_from(0x210),
            UserAddress::const_from(0x211),
        );
        let (high_obj_1, high_guard_1) = register_binder_object(
            &owner_high.proc,
            UserAddress::const_from(0x300),
            UserAddress::const_from(0x301),
        );
        let (high_obj_2, high_guard_2) = register_binder_object(
            &owner_high.proc,
            UserAddress::const_from(0x310),
            UserAddress::const_from(0x311),
        );

        for obj in [&low_obj_1, &low_obj_2, &mid_obj_1, &mid_obj_2, &high_obj_1, &high_obj_2] {
            obj.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
        }
        owner_low.proc.lock().command_queue.clear();
        owner_high.proc.lock().command_queue.clear();

        // Tear down the middle owner process before releasing the interleaved batch.
        drop(owner_mid);
        assert!(mid_obj_1.owner.upgrade().is_none());
        assert!(mid_obj_2.owner.upgrade().is_none());

        let mut actions = RefCountActions::default();
        high_guard_1.release(&mut actions);
        mid_guard_1.release(&mut actions);
        low_guard_1.release(&mut actions);
        mid_guard_2.release(&mut actions);
        high_guard_2.release(&mut actions);
        low_guard_2.release(&mut actions);
        actions.release(());

        assert!(owner_low.proc.lock().find_object(&low_obj_1.local).is_none());
        assert!(owner_low.proc.lock().find_object(&low_obj_2.local).is_none());
        let low_released: BTreeMap<_, _> = owner_low
            .proc
            .lock()
            .command_queue
            .iter()
            .filter_map(|queued| match queued.command {
                Command::ReleaseRef(local) => Some((local.weak_ref_addr, local.strong_ref_addr)),
                _ => None,
            })
            .collect();
        assert_eq!(low_released.len(), 2);
        assert!(low_released.contains_key(&low_obj_1.local.weak_ref_addr));
        assert!(low_released.contains_key(&low_obj_2.local.weak_ref_addr));

        assert!(owner_high.proc.lock().find_object(&high_obj_1.local).is_none());
        assert!(owner_high.proc.lock().find_object(&high_obj_2.local).is_none());
        let high_released: BTreeMap<_, _> = owner_high
            .proc
            .lock()
            .command_queue
            .iter()
            .filter_map(|queued| match queued.command {
                Command::ReleaseRef(local) => Some((local.weak_ref_addr, local.strong_ref_addr)),
                _ => None,
            })
            .collect();
        assert_eq!(high_released.len(), 2);
        assert!(high_released.contains_key(&high_obj_1.local.weak_ref_addr));
        assert!(high_released.contains_key(&high_obj_2.local.weak_ref_addr));
    })
    .await;
}

#[fuchsia::test]
async fn process_teardown_releases_active_transactions_and_handles_across_dead_owner() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let mut owners = [
            BinderProcessFixture::new(current_task, &device),
            BinderProcessFixture::new(current_task, &device),
            BinderProcessFixture::new(current_task, &device),
        ];
        owners.sort_by_key(|fixture| fixture.proc.weak_self.as_ptr() as usize);
        let [owner_low, owner_mid, owner_high] = owners;
        let dying_client = BinderProcessFixture::new(current_task, &device);

        // Register objects held via `dying_client.active_transactions` across `owner_low`,
        // `owner_mid`, `owner_high`, and `dying_client` itself.
        let (low_tx_obj, low_tx_guard) = register_binder_object(
            &owner_low.proc,
            UserAddress::const_from(0x500),
            UserAddress::const_from(0x501),
        );
        let (mid_tx_obj, mid_tx_guard) = register_binder_object(
            &owner_mid.proc,
            UserAddress::const_from(0x510),
            UserAddress::const_from(0x511),
        );
        let (high_tx_obj, high_tx_guard) = register_binder_object(
            &owner_high.proc,
            UserAddress::const_from(0x520),
            UserAddress::const_from(0x521),
        );
        let (self_tx_obj, self_tx_guard) = register_binder_object(
            &dying_client.proc,
            UserAddress::const_from(0x530),
            UserAddress::const_from(0x531),
        );

        // Register objects held via `dying_client.handles` (`HandleTable`) across `owner_low`,
        // `owner_mid`, and `owner_high`.
        let (low_handle_obj, low_handle_guard) = register_binder_object(
            &owner_low.proc,
            UserAddress::const_from(0x600),
            UserAddress::const_from(0x601),
        );
        let (mid_handle_obj, mid_handle_guard) = register_binder_object(
            &owner_mid.proc,
            UserAddress::const_from(0x610),
            UserAddress::const_from(0x611),
        );
        let (high_handle_obj, high_handle_guard) = register_binder_object(
            &owner_high.proc,
            UserAddress::const_from(0x620),
            UserAddress::const_from(0x621),
        );

        for obj in [
            &low_tx_obj,
            &mid_tx_obj,
            &high_tx_obj,
            &self_tx_obj,
            &low_handle_obj,
            &mid_handle_obj,
            &high_handle_obj,
        ] {
            obj.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
        }

        let (low_handle, mid_handle, high_handle) = {
            let mut client_state = dying_client.proc.lock();
            let mut dummy_actions = RefCountActions::default_released();
            let low_handle =
                client_state.handles.insert_for_transaction(low_handle_guard, &mut dummy_actions);
            let mid_handle =
                client_state.handles.insert_for_transaction(mid_handle_guard, &mut dummy_actions);
            let high_handle =
                client_state.handles.insert_for_transaction(high_handle_guard, &mut dummy_actions);
            (low_handle, mid_handle, high_handle)
        };

        let mut transient_tx =
            TransientTransactionState::new(dying_client.task(), &dying_client.proc);
        transient_tx.push_guard(high_tx_guard);
        transient_tx.push_guard(mid_tx_guard);
        transient_tx.push_guard(low_tx_guard);
        transient_tx.push_guard(self_tx_guard);
        transient_tx.push_handle(low_handle);
        transient_tx.push_handle(mid_handle);
        transient_tx.push_handle(high_handle);
        dying_client.proc.lock().active_transactions.insert(
            UserAddress::const_from(0x700),
            ActiveTransaction {
                request_type: RequestType::RequestResponse,
                is_pending: true,
                state: transient_tx.into_state(),
            }
            .into(),
        );

        // Make two worker threads available on `owner_high` so we also verify that
        // `active_transactions` and `HandleTable` share a single `drop_actions` batch on the
        // group ordered after the dead `owner_mid` chunk.
        let high_aux_task = owner_high.task().clone_task_for_test(
            (starnix_uapi::CLONE_VM
                | starnix_uapi::CLONE_FS
                | starnix_uapi::CLONE_FILES
                | starnix_uapi::CLONE_SIGHAND
                | starnix_uapi::CLONE_THREAD) as u64,
            None,
        );
        let high_aux_thread = owner_high
            .proc
            .find_or_register_thread(&high_aux_task)
            .expect("register high_aux_thread");
        {
            let mut high_state = owner_high.proc.lock();
            owner_high.thread.lock().registration = RegistrationState::Main;
            high_aux_thread
                .lock()
                .handle_looper_registration(&mut high_state, RegistrationState::Auxiliary)
                .expect("register high_aux_thread looper");
        }

        owner_low.proc.lock().command_queue.clear();
        owner_high.proc.lock().command_queue.clear();
        owner_high.thread.lock().command_queue.commands.clear();
        high_aux_thread.lock().command_queue.commands.clear();

        let high_wait_aux = high_aux_thread.lock().begin_wait();
        let high_wait_main = owner_high.thread.lock().begin_wait();

        // Kill `owner_mid` first so its chunk is already dead when `dying_client` tears down.
        drop(owner_mid);
        assert!(mid_tx_obj.owner.upgrade().is_none());
        assert!(mid_handle_obj.owner.upgrade().is_none());

        // Tear down `dying_client`, releasing both `active_transactions` and `HandleTable`.
        drop(dying_client);

        assert!(owner_low.proc.lock().find_object(&low_tx_obj.local).is_none());
        assert!(owner_low.proc.lock().find_object(&low_handle_obj.local).is_none());
        assert_eq!(owner_low.proc.lock().command_queue.len(), 2);

        assert!(owner_high.proc.lock().find_object(&high_tx_obj.local).is_none());
        assert!(owner_high.proc.lock().find_object(&high_handle_obj.local).is_none());
        assert_eq!(owner_high.proc.lock().command_queue.len(), 0);
        assert_eq!(owner_high.thread.lock().command_queue.len(), 2);
        assert_eq!(high_aux_thread.lock().command_queue.len(), 0);
        assert_eq!(high_wait_main.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_eq!(
            high_wait_aux.block_until(None, zx::MonotonicInstant::ZERO),
            Err(WakeReason::DeadlineExpired)
        );

        high_aux_thread.release(kernel);
        owner_high.proc.unregister_thread(kernel, &high_aux_task.tid);
        high_aux_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn ref_count_actions_batch_commands_per_owner_process() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);

        const NUM_OBJECTS: u64 = 6;
        let register_objects = |base: u64| {
            (0..NUM_OBJECTS)
                .map(|i| {
                    let addr = base + i * 0x10;
                    let (object, guard) = register_binder_object(
                        &owner.proc,
                        UserAddress::const_from(addr),
                        UserAddress::const_from(addr + 1),
                    );
                    object
                        .ack_acquire(&mut RefCountActions::default_released())
                        .expect("ack_acquire");
                    (object, guard)
                })
                .unzip::<_, _, Vec<_>, Vec<_>>()
        };

        // Make the owner thread available.
        owner.thread.lock().registration = RegistrationState::Main;
        let reader_guard = owner.thread.lock().begin_wait();

        // Releasing all the objects at once delivers all the ReleaseRef commands to the
        // single available thread, instead of only the first one.
        let (objects, guards) = register_objects(0x1000);
        let mut actions = RefCountActions::default();
        for guard in guards {
            guard.release(&mut actions);
        }
        actions.release(());
        let released: Vec<LocalBinderObject> = owner
            .thread
            .lock()
            .command_queue
            .commands
            .iter()
            .map(|q| match q.command {
                Command::ReleaseRef(local) => local,
                ref command => panic!("unexpected command {command:?}"),
            })
            .collect();
        assert_eq!(released.len(), objects.len());
        for object in &objects {
            assert!(released.contains(&object.local));
            assert!(owner.proc.lock().find_object(&object.local).is_none());
        }
        assert!(owner.proc.lock().command_queue.is_empty());
        assert!(owner.proc.available_threads.is_empty());
        assert_eq!(reader_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        while owner.thread.lock().command_queue.pop_front().is_some() {}

        // Without an available thread, all the commands go to the process queue.
        let (objects, guards) = register_objects(0x2000);
        let mut actions = RefCountActions::default();
        for guard in guards {
            guard.release(&mut actions);
        }
        actions.release(());
        assert!(owner.thread.lock().command_queue.is_empty());
        let released: Vec<LocalBinderObject> = owner
            .proc
            .lock()
            .command_queue
            .iter()
            .map(|q| match q.command {
                Command::ReleaseRef(local) => local,
                ref command => panic!("unexpected command {command:?}"),
            })
            .collect();
        assert_eq!(released.len(), objects.len());
        for object in &objects {
            assert!(released.contains(&object.local));
        }
    })
    .await;
}

#[fuchsia::test]
async fn ref_count_operations_sharing_actions_net_out() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let owner = BinderProcessFixture::new(current_task, &device);
        let client = BinderProcessFixture::new(current_task, &device);

        let local_obj = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x7000),
            strong_ref_addr: UserAddress::from(0x8000),
        };
        let guard = owner
            .proc
            .lock()
            .find_or_register_object(&owner.thread, local_obj, BinderObjectFlags::empty())
            .expect("find_or_register_object");
        let handle = client
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());
        handle_refcount_operation_done(
            &owner.proc,
            starnix_uapi::binder_driver_command_protocol_BC_ACQUIRE_DONE,
            local_obj,
        )
        .expect("BC_ACQUIRE_DONE");
        while owner.thread.lock().command_queue.pop_front().is_some() {}

        // Like several commands in a single write buffer: a weak increment immediately
        // followed by a weak decrement nets out, and no command is sent to the owner.
        let mut actions = RefCountActions::default();
        for command in [
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS,
            starnix_uapi::binder_driver_command_protocol_BC_DECREFS,
            starnix_uapi::binder_driver_command_protocol_BC_INCREFS,
            starnix_uapi::binder_driver_command_protocol_BC_DECREFS,
        ] {
            client
                .proc
                .handle_refcount_operation(command, handle, &mut actions)
                .expect("refcount operation");
        }
        actions.release(());
        assert!(owner.thread.lock().command_queue.is_empty());
        assert!(owner.proc.lock().command_queue.is_empty());
        assert!(owner.proc.lock().find_object(&local_obj).is_some());

        // Releasing the last strong reference sends ReleaseRef and forgets the object.
        let mut actions = RefCountActions::default();
        client
            .proc
            .handle_refcount_operation(
                starnix_uapi::binder_driver_command_protocol_BC_RELEASE,
                handle,
                &mut actions,
            )
            .expect("BC_RELEASE");
        actions.release(());
        assert_matches!(
            owner.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::ReleaseRef(o), .. }) if *o == local_obj
        );
        assert!(owner.proc.lock().find_object(&local_obj).is_none());
    })
    .await;
}

#[fuchsia::test]
async fn oneway_transactions_with_handles_free_buffer_releases_handles() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Register the target binder object on the receiver and give the sender a handle to it.
        const TARGET_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (target_object, target_guard) =
            register_binder_object(&receiver.proc, TARGET_ADDR, (TARGET_ADDR + 1u64).unwrap());
        let target_handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(target_guard, &mut RefCountActions::default_released());

        // Map userspace memory in the sender containing a BINDER_TYPE_BINDER payload object.
        const PAYLOAD_WEAK_ADDR: UserAddress = UserAddress::const_from(0x50);
        const PAYLOAD_STRONG_ADDR: UserAddress = UserAddress::const_from(0x51);
        let data_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        let offsets_addr = (data_addr + std::mem::size_of::<flat_binder_object>() as u64).unwrap();
        let flat_obj_bytes = struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: 0,
            cookie: PAYLOAD_STRONG_ADDR.ptr() as u64,
            __bindgen_anon_1.binder: PAYLOAD_WEAK_ADDR.ptr() as u64,
        });
        current_task.write_memory(data_addr, &flat_obj_bytes).expect("write flat obj");
        current_task
            .write_memory(offsets_addr, &(0 as binder_uintptr_t).to_ne_bytes())
            .expect("write offset");

        // Send the first oneway transaction carrying the BINDER_TYPE_BINDER object.
        const FIRST_CODE: u32 = 101;
        let first_tx = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_CODE,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
                data_size: std::mem::size_of::<flat_binder_object>() as u64,
                offsets_size: std::mem::size_of::<binder_uintptr_t>() as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), first_tx)
            .expect("first oneway transaction with handle");

        // Queue a second oneway transaction on the same target object.
        const SECOND_CODE: u32 = 102;
        let second_tx = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: SECOND_CODE,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 { handle: target_handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), second_tx)
            .expect("second oneway transaction queued");

        // While the first transaction is active, the receiver's handle table holds a strong
        // reference to the payload binder object at handle index 0.
        let (_, guard) = receiver
            .proc
            .lock()
            .handles
            .get(0)
            .expect("receiver must hold strong ref on translated handle before BC_FREE_BUFFER");
        guard.release(&mut RefCountActions::default_released());
        assert_eq!(target_object.lock().oneway_transactions.len(), 1);

        let first_buffer_addr =
            match receiver.proc.lock().command_queue.pop_front().expect("first oneway queued") {
                QueuedCommand {
                    command:
                        Command::OnewayTransaction(TransactionData {
                            code: FIRST_CODE,
                            buffers: TransactionBuffers { data, .. },
                            ..
                        }),
                    ..
                } => data.address,
                _ => panic!("unexpected command"),
            };

        // Freeing the first buffer must release the temporary strong handle reference AND
        // advance the oneway queue to schedule the second transaction.
        receiver
            .proc
            .handle_free_buffer(first_buffer_addr)
            .expect("handle_free_buffer first transaction");

        assert!(
            receiver.proc.lock().handles.get(0).is_none(),
            "temporary strong handle ref must be dropped after BC_FREE_BUFFER"
        );
        assert!(
            target_object.lock().oneway_transactions.is_empty(),
            "second oneway transaction must be dequeued from object"
        );

        let second_buffer_addr = match receiver
            .proc
            .lock()
            .command_queue
            .pop_front()
            .expect("second oneway scheduled")
        {
            QueuedCommand {
                command:
                    Command::OnewayTransaction(TransactionData {
                        code: SECOND_CODE,
                        buffers: TransactionBuffers { data, .. },
                        ..
                    }),
                ..
            } => data.address,
            _ => panic!("unexpected command"),
        };
        receiver
            .proc
            .handle_free_buffer(second_buffer_addr)
            .expect("handle_free_buffer second transaction");
        assert!(!target_object.lock().handling_oneway_transaction);
    })
    .await;
}

// Fields drop in declaration order: the process fixtures must be dropped before `device`, because
// `BinderProcessFixture::drop` releases its process through the device.
struct NodeInfoFixture {
    object: Arc<BinderObject>,
    owner: Option<BinderProcessFixture>,
    manager: BinderProcessFixture,
    manager_handle: Handle,
    info_addr: UserAddress,
    device: BinderDevice,
}

impl NodeInfoFixture {
    fn new(current_task: &CurrentTask, register_cm: bool) -> Self {
        let device = BinderDevice::default();
        let manager = BinderProcessFixture::new_current(current_task, &device);
        let owner = BinderProcessFixture::new(current_task, &device);
        if register_cm {
            Self::set_context_mgr(&device, current_task, &manager.proc);
        }
        const WEAK_ADDR: UserAddress = UserAddress::const_from(0x100);
        const STRONG_ADDR: UserAddress = UserAddress::const_from(0x101);
        let (object, guard) = register_binder_object(&owner.proc, WEAK_ADDR, STRONG_ADDR);
        handle_refcount_operation_done(&owner.proc, BC_ACQUIRE_DONE, object.local)
            .expect("BC_ACQUIRE_DONE");
        let manager_handle = manager
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());
        let info_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
        Self { device, manager, owner: Some(owner), object, manager_handle, info_addr }
    }

    fn owner(&self) -> &BinderProcessFixture {
        self.owner.as_ref().expect("owner still alive")
    }

    fn drop_owner(&mut self) {
        drop(self.owner.take());
    }

    fn send_oneway_transaction(&self, current_task: &CurrentTask, code: u32) {
        let tx = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code,
                flags: transaction_flags_TF_ONE_WAY,
                target: binder_transaction_data__bindgen_ty_1 {
                    handle: self.manager_handle.into(),
                },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };
        self.device
            .handle_transaction(&self.manager.context(current_task), &mut Vec::new(), tx)
            .expect("oneway transaction");
    }

    fn set_context_mgr(device: &BinderDevice, current_task: &CurrentTask, proc: &BinderProcess) {
        device
            .ioctl(
                current_task,
                proc,
                None,
                uapi::BINDER_SET_CONTEXT_MGR,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect("BINDER_SET_CONTEXT_MGR");
    }

    fn acquire_handle(&self, proc: &BinderProcess) -> Handle {
        let guard = self.object.inc_strong_checked().expect("inc_strong_checked");
        proc.lock().handles.insert_for_transaction(guard, &mut RefCountActions::default_released())
    }

    fn query(
        &self,
        current_task: &CurrentTask,
        proc: &BinderProcess,
        input: binder_node_info_for_ref,
    ) -> Result<binder_node_info_for_ref, Errno> {
        let user_ref = UserRef::<binder_node_info_for_ref>::new(self.info_addr);
        current_task.write_object(user_ref, &input).expect("write binder_node_info_for_ref");
        self.device.ioctl(
            current_task,
            proc,
            None,
            uapi::BINDER_GET_NODE_INFO_FOR_REF,
            self.info_addr.into(),
            Vec::new(),
        )?;
        Ok(current_task.read_object(user_ref).expect("read binder_node_info_for_ref"))
    }

    fn query_handle(
        &self,
        current_task: &CurrentTask,
        proc: &BinderProcess,
        handle: u32,
    ) -> Result<binder_node_info_for_ref, Errno> {
        self.query(current_task, proc, binder_node_info_for_ref { handle, ..Default::default() })
    }

    fn query_manager_handle(
        &self,
        current_task: &CurrentTask,
    ) -> Result<binder_node_info_for_ref, Errno> {
        self.query_handle(current_task, &self.manager.proc, self.manager_handle.into())
    }
}

#[fuchsia::test]
async fn get_node_info_for_ref_tracks_client_strong_counts() {
    spawn_kernel_and_run(async |current_task| {
        let env = NodeInfoFixture::new(current_task, true);
        let client_1 = BinderProcessFixture::new(current_task, &env.device);
        let client_2 = BinderProcessFixture::new(current_task, &env.device);

        // 0 external clients: only the context manager holds a strong ref.
        let info = env.query_manager_handle(current_task).expect("0 clients");
        assert_eq!(info.handle, u32::from(env.manager_handle));
        assert_eq!(info.strong_count, 1);
        assert_eq!(info.weak_count, 0);
        assert_eq!(info.reserved1, 0);
        assert_eq!(info.reserved2, 0);
        assert_eq!(info.reserved3, 0);

        // 1 external client acquires a handle; a second acquire in the same client does not
        // increment the node count.
        let c1_handle = env.acquire_handle(&client_1.proc);
        handle_refcount_operation(&client_1.proc, BC_ACQUIRE, c1_handle)
            .expect("c1 second BC_ACQUIRE");
        assert_eq!(env.query_manager_handle(current_task).expect("1 client").strong_count, 2);

        // 2 external clients: strong_count rises to 3.
        let _c2_handle = env.acquire_handle(&client_2.proc);
        assert_eq!(env.query_manager_handle(current_task).expect("2 clients").strong_count, 3);

        // Client 1 releases one of its two strong refs: still holds the handle, count stays 3.
        handle_refcount_operation(&client_1.proc, BC_RELEASE, c1_handle)
            .expect("c1 first BC_RELEASE");
        assert_eq!(
            env.query_manager_handle(current_task).expect("after partial release").strong_count,
            3
        );

        // Client 1 releases its last strong ref: strong_count drops to 2.
        handle_refcount_operation(&client_1.proc, BC_RELEASE, c1_handle)
            .expect("c1 final BC_RELEASE");
        assert_eq!(
            env.query_manager_handle(current_task).expect("after client 1 release").strong_count,
            2
        );

        // Client 2 exits without explicit BC_RELEASE: process teardown drops count back to 1.
        drop(client_2);
        assert_eq!(
            env.query_manager_handle(current_task).expect("after client 2 exit").strong_count,
            1
        );

        handle_refcount_operation(&env.manager.proc, BC_RELEASE, env.manager_handle)
            .expect("manager BC_RELEASE");
    })
    .await;
}

#[fuchsia::test]
async fn get_node_info_for_ref_rejects_non_context_manager() {
    spawn_kernel_and_run(async |current_task| {
        let env = NodeInfoFixture::new(current_task, false);
        let non_manager = BinderProcessFixture::new(current_task, &env.device);
        let handle = env.acquire_handle(&non_manager.proc);

        // Before any context manager is registered, valid and unknown handles return EPERM
        // (authorization runs before handle lookup).
        for query_handle in [u32::from(handle), 99u32] {
            assert_eq!(
                env.query_handle(current_task, &non_manager.proc, query_handle)
                    .expect_err("expected EPERM when no context manager exists"),
                errno!(EPERM)
            );
        }

        // After another process registers as context manager, non-manager still gets EPERM.
        NodeInfoFixture::set_context_mgr(&env.device, current_task, &env.manager.proc);
        for query_handle in [u32::from(handle), 99u32] {
            assert_eq!(
                env.query_handle(current_task, &non_manager.proc, query_handle)
                    .expect_err("expected EPERM for non-context-manager"),
                errno!(EPERM)
            );
        }

        handle_refcount_operation(&non_manager.proc, BC_RELEASE, handle)
            .expect("non_manager BC_RELEASE");
        handle_refcount_operation(&env.manager.proc, BC_RELEASE, env.manager_handle)
            .expect("manager BC_RELEASE");
    })
    .await;
}

#[fuchsia::test]
async fn get_node_info_for_ref_validates_inputs_and_handles() {
    spawn_kernel_and_run(async |current_task| {
        let env = NodeInfoFixture::new(current_task, true);
        let other = BinderProcessFixture::new(current_task, &env.device);

        // Null user argument returns EFAULT, matching Linux.
        let err = env
            .device
            .ioctl(
                current_task,
                &env.manager.proc,
                None,
                uapi::BINDER_GET_NODE_INFO_FOR_REF,
                UserAddress::NULL.into(),
                Vec::new(),
            )
            .expect_err("null user_arg should fail");
        assert_eq!(err, errno!(EFAULT));

        // Non-zero strong_count, weak_count, or reserved1..3 return EINVAL.
        let h = u32::from(env.manager_handle);
        for bad in [
            binder_node_info_for_ref { handle: h, strong_count: 1, ..Default::default() },
            binder_node_info_for_ref { handle: h, weak_count: 1, ..Default::default() },
            binder_node_info_for_ref { handle: h, reserved1: 1, ..Default::default() },
            binder_node_info_for_ref { handle: h, reserved2: 1, ..Default::default() },
            binder_node_info_for_ref { handle: h, reserved3: 1, ..Default::default() },
        ] {
            assert_eq!(
                env.query(current_task, &env.manager.proc, bad).expect_err("bad input"),
                errno!(EINVAL)
            );
        }

        // Non-zero field validation runs before the context-manager permission check.
        assert_eq!(
            env.query(
                current_task,
                &other.proc,
                binder_node_info_for_ref { handle: 1, reserved1: 1, ..Default::default() },
            )
            .expect_err("reserved1 on non-manager should fail with EINVAL before EPERM"),
            errno!(EINVAL)
        );

        // Handle 0 (ContextManager) and an unknown handle return EINVAL.
        for bad_handle in [0u32, 99u32] {
            assert_eq!(
                env.query_handle(current_task, &env.manager.proc, bad_handle)
                    .expect_err("bad handle"),
                errno!(EINVAL)
            );
        }

        // Remote BC_INCREFS does not increment weak_count (Linux reports only local weak refs),
        // and a weak-only handle returns EINVAL even while another process keeps the node alive.
        let other_handle = env.acquire_handle(&other.proc);
        handle_refcount_operation(&env.manager.proc, BC_INCREFS, env.manager_handle)
            .expect("manager BC_INCREFS");
        handle_refcount_operation_done(&env.owner().proc, BC_INCREFS_DONE, env.object.local)
            .expect("BC_INCREFS_DONE");
        let info = env.query_manager_handle(current_task).expect("strong + weak handle");
        assert_eq!(info.handle, u32::from(env.manager_handle));
        assert_eq!(info.strong_count, 2);
        assert_eq!(info.weak_count, 0);
        assert_eq!(info.reserved1, 0);
        assert_eq!(info.reserved2, 0);
        assert_eq!(info.reserved3, 0);

        handle_refcount_operation(&env.manager.proc, BC_RELEASE, env.manager_handle)
            .expect("manager BC_RELEASE");
        assert_eq!(
            env.query_manager_handle(current_task).expect_err("weak-only handle should fail"),
            errno!(EINVAL)
        );

        handle_refcount_operation(&env.manager.proc, BC_DECREFS, env.manager_handle)
            .expect("manager BC_DECREFS");
        handle_refcount_operation(&other.proc, BC_RELEASE, other_handle).expect("other BC_RELEASE");
    })
    .await;
}

#[fuchsia::test]
async fn get_node_info_for_ref_counts_in_flight_transaction_until_buffer_freed() {
    spawn_kernel_and_run(async |current_task| {
        let env = NodeInfoFixture::new(current_task, true);

        // Send a oneway transaction from manager targeting the owner's object: the driver holds
        // a temporary strong reference on the target object until the owner frees the buffer.
        env.send_oneway_transaction(current_task, 7);

        let info = env.query_manager_handle(current_task).expect("during in-flight transaction");
        assert_eq!(info.strong_count, 2);
        assert_eq!(info.weak_count, 0);

        let buffer_addr =
            match env.owner().proc.lock().command_queue.pop_front().expect("oneway queued") {
                QueuedCommand {
                    command:
                        Command::OnewayTransaction(TransactionData {
                            buffers: TransactionBuffers { data, .. },
                            ..
                        }),
                    ..
                } => data.address,
                other => panic!("unexpected command: {:?}", other),
            };
        env.owner().proc.handle_free_buffer(buffer_addr).expect("handle_free_buffer");

        // Once the transaction buffer is freed, strong_count returns to 1.
        let info = env.query_manager_handle(current_task).expect("after BC_FREE_BUFFER");
        assert_eq!(info.strong_count, 1);
        assert_eq!(info.weak_count, 0);

        handle_refcount_operation(&env.manager.proc, BC_RELEASE, env.manager_handle)
            .expect("manager BC_RELEASE");
    })
    .await;
}

#[fuchsia::test]
async fn get_node_info_for_ref_succeeds_for_dead_node() {
    spawn_kernel_and_run(async |current_task| {
        let mut env = NodeInfoFixture::new(current_task, true);
        let client = BinderProcessFixture::new(current_task, &env.device);
        let client_handle = env.acquire_handle(&client.proc);

        // Subscribe to death notifications and queue an in-flight oneway transaction so the
        // owner holds an active-transaction ref (manager + client + tx = 3).
        const DEATH_COOKIE: binder_uintptr_t = 0xdead_beef;
        env.manager
            .proc
            .handle_request_death_notification(env.manager_handle, DEATH_COOKIE)
            .expect("request death notification");
        env.send_oneway_transaction(current_task, 9);
        assert_eq!(
            env.query_manager_handle(current_task).expect("before owner exit").strong_count,
            3
        );

        // Owning process exits before the context manager processes BR_DEAD_BINDER.
        env.drop_owner();
        assert!(env.object.owner.upgrade().is_none());
        assert_matches!(
            env.manager.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::DeadBinder(DEATH_COOKIE), .. })
        );

        // The ioctl still succeeds and reports the remaining remote strong count (in-flight
        // transaction refs owned by the exited process are dropped: 3 -> 2).
        let info = env.query_manager_handle(current_task).expect("dead node with client");
        assert_eq!(info.handle, u32::from(env.manager_handle));
        assert_eq!(info.strong_count, 2);
        assert_eq!(info.weak_count, 0);
        assert_eq!(info.reserved1, 0);
        assert_eq!(info.reserved2, 0);
        assert_eq!(info.reserved3, 0);

        // Once the external client releases its handle, strong_count drops to 1.
        handle_refcount_operation(&client.proc, BC_RELEASE, client_handle)
            .expect("client BC_RELEASE");
        let info = env.query_manager_handle(current_task).expect("dead node manager only");
        assert_eq!(info.strong_count, 1);
        assert_eq!(info.weak_count, 0);

        handle_refcount_operation(&env.manager.proc, BC_RELEASE, env.manager_handle)
            .expect("manager BC_RELEASE");
    })
    .await;
}
