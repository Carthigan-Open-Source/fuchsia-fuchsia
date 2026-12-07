// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{BASE_ADDR, BinderProcessFixture, VMO_LENGTH, register_binder_object};
use crate::binder::BinderDevice;
use crate::objects::{
    BinderObject, BinderObjectFlags, Handle, LocalBinderObject, RefCountActions, TransactionData,
};
use crate::shared_memory::{SharedMemory, TransactionBuffers};
use crate::thread::{Command, QueuedCommand, TransactionError};
use crate::user_memory_cursor::UserMemoryCursor;
use assert_matches::assert_matches;
use fidl::endpoints::DiscoverableProtocolMarker as _;
use fidl_fuchsia_starnix_binder as fbinder;
use fidl_fuchsia_starnix_binder::FileFlags;
use futures::StreamExt as _;
use memoffset::offset_of;
use starnix_core::device::mem::new_null_file;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{MemoryAccessor, MemoryAccessorExt, PAGE_SIZE};
use starnix_core::testing::*;
use starnix_core::vfs::{FdFlags, FdNumber};
use starnix_types::ownership::{OwnedRef, Releasable};
use starnix_uapi::errors::EBADF;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::union::struct_with_union_into_bytes;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::{
    BINDER_BUFFER_FLAG_HAS_PARENT, BINDER_TYPE_BINDER, BINDER_TYPE_FD, BINDER_TYPE_FDA,
    BINDER_TYPE_HANDLE, BINDER_TYPE_PTR, BINDER_TYPE_WEAK_HANDLE, binder_buffer_object,
    binder_fd_array_object, binder_fd_object, binder_object_header, binder_transaction_data,
    binder_transaction_data__bindgen_ty_1, binder_transaction_data__bindgen_ty_2,
    binder_transaction_data__bindgen_ty_2__bindgen_ty_1, binder_transaction_data_sg,
    binder_uintptr_t, errno, flat_binder_object,
};
use std::sync::Arc;
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes, KnownLayout};

#[fuchsia::test]
async fn copy_transaction_data_between_processes() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Explicitly install a VMO that we can read from later.
        let memory =
            MemoryObject::from(zx::Vmo::create(VMO_LENGTH as u64).expect("failed to create VMO"));
        *receiver.proc.shared_memory.lock() = Some(
            SharedMemory::map(&memory, BASE_ADDR, VMO_LENGTH).expect("failed to map shared memory"),
        );

        // Map some memory for process 1.
        let data_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);

        // Write transaction data in process 1.
        const BINDER_DATA: &[u8; 8] = b"binder!!";
        let mut transaction_data = vec![];
        transaction_data.extend(BINDER_DATA);
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr: binder_object_header { type_: BINDER_TYPE_HANDLE },
            flags: 0,
            __bindgen_anon_1.handle: 0,
            cookie: 0,
        }));

        let offsets_addr = (data_addr
            + current_task
                .write_memory(data_addr, &transaction_data)
                .expect("failed to write transaction data"))
        .unwrap();

        // Write the offsets data (where in the data buffer `flat_binder_object`s are).
        let offsets_data: u64 = BINDER_DATA.len() as u64;
        current_task
            .write_object(UserRef::new(offsets_addr), &offsets_data)
            .expect("failed to write offsets buffer");

        // Construct the `binder_transaction_data` struct that contains pointers to the data and
        // offsets buffers.
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 1,
                flags: 0,
                sender_pid: sender.proc.key.id,
                sender_euid: 0,
                target: binder_transaction_data__bindgen_ty_1 { handle: 0 },
                cookie: 0,
                data_size: transaction_data.len() as u64,
                offsets_size: std::mem::size_of::<u64>() as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
            },
            buffers_size: 0,
        };

        // Copy the data from process 1 to process 2
        let security_context = "hello\0".into();
        let (buffers, transaction_state) = device
            .copy_transaction_buffers(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &transaction,
                Some(security_context),
            )
            .expect("copy data");
        let data_buffer = buffers.data;
        let offsets_buffer = buffers.offsets;
        let security_context_buffer = buffers.security_context.expect("security_context");

        // Check that the returned buffers are in-bounds of process 2's shared memory.
        assert!(data_buffer.address >= BASE_ADDR);
        assert!(data_buffer.address < BASE_ADDR.checked_add(VMO_LENGTH).unwrap());
        assert!(offsets_buffer.address >= BASE_ADDR);
        assert!(offsets_buffer.address < BASE_ADDR.checked_add(VMO_LENGTH).unwrap());
        assert!(security_context_buffer.address >= BASE_ADDR);
        assert!(security_context_buffer.address < BASE_ADDR.checked_add(VMO_LENGTH).unwrap());

        // Verify the contents of the copied data in process 2's shared memory VMO.
        let mut buffer = [0u8; BINDER_DATA.len() + std::mem::size_of::<flat_binder_object>()];
        memory
            .read(&mut buffer, (data_buffer.address - BASE_ADDR) as u64)
            .expect("failed to read data");
        assert_eq!(&buffer[..], &transaction_data);

        let mut buffer = [0u8; std::mem::size_of::<u64>()];
        memory
            .read(&mut buffer, (offsets_buffer.address - BASE_ADDR) as u64)
            .expect("failed to read offsets");
        assert_eq!(&buffer[..], offsets_data.as_bytes());
        let mut buffer = vec![0u8; security_context.len()];
        memory
            .read(&mut buffer[..], (security_context_buffer.address - BASE_ADDR) as u64)
            .expect("failed to read security_context");
        assert_eq!(&buffer[..], security_context);
        transaction_state.release(());
    })
    .await;
}

#[fuchsia::test]
async fn transaction_translate_binder_leaving_process() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        const BINDER_OBJECT: LocalBinderObject = LocalBinderObject {
            weak_ref_addr: UserAddress::const_from(0x0000000000000010),
            strong_ref_addr: UserAddress::const_from(0x0000000000000100),
        };

        const DATA_PREAMBLE: &[u8; 8] = b"stuff\0\0\0";

        let mut transaction_data = vec![];
        transaction_data.extend(DATA_PREAMBLE);
        let offsets = [transaction_data.len() as binder_uintptr_t];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: 0,
            cookie: BINDER_OBJECT.strong_ref_addr.ptr() as u64,
            __bindgen_anon_1.binder: BINDER_OBJECT.weak_ref_addr.ptr() as u64,
        }));

        const EXPECTED_HANDLE: Handle = Handle::from_raw(1);

        let transaction_state = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles");

        // Verify that the new handle was returned in `transaction_state` so that it gets dropped
        // at the end of the transaction.
        assert_eq!(transaction_state.state.as_ref().unwrap().handles[0], EXPECTED_HANDLE);

        // Verify that the transaction data was mutated.
        let mut expected_transaction_data = vec![];
        expected_transaction_data.extend(DATA_PREAMBLE);
        expected_transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: EXPECTED_HANDLE.into(),
        }));
        assert_eq!(&expected_transaction_data, &transaction_data);

        // Verify that a handle was created in the receiver.
        let (object, guard) = receiver
            .proc
            .lock()
            .handles
            .get(EXPECTED_HANDLE.object_index())
            .expect("expected handle not present");
        guard.release(&mut RefCountActions::default_released());
        assert_eq!(object.owner.as_ptr(), OwnedRef::as_ptr(&sender.proc));
        assert_eq!(object.local, BINDER_OBJECT);

        // Verify that a strong acquire command is sent to the sender process (on the same thread
        // that sent the transaction).
        assert_matches!(
            sender.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::AcquireRef(BINDER_OBJECT), .. })
        );
        transaction_state.release(());
    })
    .await;
}

#[fuchsia::test]
async fn transaction_translate_binder_handle_entering_owning_process() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        let (binder_object, guard) = register_binder_object(
            &receiver.proc,
            UserAddress::from(0x0000000000000010),
            UserAddress::from(0x0000000000000100),
        );
        scopeguard::defer! {
            binder_object.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");
            binder_object.apply_deferred_refcounts();
        }

        // Pretend the binder object was given to the sender earlier, so it can be sent back.
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());
        // Clear the strong reference.
        scopeguard::defer! {
            sender.proc.lock().handles.dec_strong(handle.object_index(), &mut RefCountActions::default_released()).expect("dec_strong");
        }

        const DATA_PREAMBLE: &[u8; 8] = b"stuff\0\0\0";

        let mut transaction_data = vec![];
        transaction_data.extend(DATA_PREAMBLE);
        let offsets = [transaction_data.len() as binder_uintptr_t];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: handle.into(),
        }));

        device
            .translate_objects(&sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles")
            .release(());

        // Verify that the transaction data was mutated.
        let mut expected_transaction_data = vec![];
        expected_transaction_data.extend(DATA_PREAMBLE);
        expected_transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: 0,
            cookie: binder_object.local.strong_ref_addr.ptr() as u64,
            __bindgen_anon_1.binder: binder_object.local.weak_ref_addr.ptr() as u64,
        }));
        assert_eq!(&expected_transaction_data, &transaction_data);
    }).await;
}

#[fuchsia::test]
async fn transaction_translate_binder_handle_passed_between_non_owning_processes() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let owner = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        let binder_object = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x0000000000000010),
            strong_ref_addr: UserAddress::from(0x0000000000000100),
        };

        const SENDING_HANDLE: Handle = Handle::from_raw(1);
        const RECEIVING_HANDLE: Handle = Handle::from_raw(2);

        // Pretend the binder object was given to the sender earlier.
        let (_, guard) = BinderObject::new(&owner.proc, binder_object, BinderObjectFlags::empty());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());
        assert_eq!(SENDING_HANDLE, handle);

        // Give the receiver another handle so that the input handle number and output handle
        // number aren't the same.
        let (_, guard) = BinderObject::new(
            &owner.proc,
            LocalBinderObject::default(),
            BinderObjectFlags::empty(),
        );
        receiver
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const DATA_PREAMBLE: &[u8; 8] = b"stuff\0\0\0";

        let mut transaction_data = vec![];
        transaction_data.extend(DATA_PREAMBLE);
        let offsets = [transaction_data.len() as binder_uintptr_t];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: SENDING_HANDLE.into(),
        }));

        let transaction_state = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles");

        // Verify that the new handle was returned in `transaction_state` so that it gets dropped
        // at the end of the transaction.
        assert_eq!(transaction_state.state.as_ref().unwrap().handles[0], RECEIVING_HANDLE);

        // Verify that the transaction data was mutated.
        let mut expected_transaction_data = vec![];
        expected_transaction_data.extend(DATA_PREAMBLE);
        expected_transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: RECEIVING_HANDLE.into(),
        }));
        assert_eq!(&expected_transaction_data, &transaction_data);

        // Verify that a handle was created in the receiver.
        let (object, guard) = receiver
            .proc
            .lock()
            .handles
            .get(RECEIVING_HANDLE.object_index())
            .expect("expected handle not present");
        guard.release(&mut RefCountActions::default_released());
        assert_eq!(object.owner.as_ptr(), OwnedRef::as_ptr(&owner.proc));
        assert_eq!(object.local, binder_object);
        transaction_state.release(());
    })
    .await;
}

#[fuchsia::test]
async fn transaction_translate_binder_handles_with_same_address() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let other_proc = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        let binder_object_addr = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x0000000000000010),
            strong_ref_addr: UserAddress::from(0x0000000000000100),
        };

        const SENDING_HANDLE_SENDER: Handle = Handle::from_raw(1);
        const SENDING_HANDLE_OTHER: Handle = Handle::from_raw(2);
        const RECEIVING_HANDLE_SENDER: Handle = Handle::from_raw(2);
        const RECEIVING_HANDLE_OTHER: Handle = Handle::from_raw(3);

        // Add both objects (sender owned and other owned) to sender handle table.
        let (_, sender_guard) =
            BinderObject::new(&sender.proc, binder_object_addr, BinderObjectFlags::empty());
        let (_, other_guard) =
            BinderObject::new(&other_proc.proc, binder_object_addr, BinderObjectFlags::empty());
        assert_eq!(
            sender
                .proc
                .lock()
                .handles
                .insert_for_transaction(sender_guard, &mut RefCountActions::default_released()),
            SENDING_HANDLE_SENDER
        );
        assert_eq!(
            sender
                .proc
                .lock()
                .handles
                .insert_for_transaction(other_guard, &mut RefCountActions::default_released()),
            SENDING_HANDLE_OTHER
        );

        // Give the receiver another handle so that the input handle numbers and output handle
        // numbers aren't the same.
        let (_, guard) = BinderObject::new(
            &other_proc.proc,
            LocalBinderObject::default(),
            BinderObjectFlags::empty(),
        );
        receiver
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        const DATA_PREAMBLE: &[u8; 8] = b"stuff\0\0\0";

        let mut transaction_data = vec![];
        let mut offsets = vec![];
        transaction_data.extend(DATA_PREAMBLE);
        offsets.push(transaction_data.len() as binder_uintptr_t);
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: SENDING_HANDLE_SENDER.into(),
        }));
        offsets.push(transaction_data.len() as binder_uintptr_t);
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: SENDING_HANDLE_OTHER.into(),
        }));

        let transaction_state = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles");

        // Verify that the new handles were returned in `transaction_state` so that it gets dropped
        // at the end of the transaction.
        assert_eq!(transaction_state.state.as_ref().unwrap().handles[0], RECEIVING_HANDLE_SENDER);
        assert_eq!(transaction_state.state.as_ref().unwrap().handles[1], RECEIVING_HANDLE_OTHER);

        // Verify that the transaction data was mutated.
        let mut expected_transaction_data = vec![];
        expected_transaction_data.extend(DATA_PREAMBLE);
        expected_transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: RECEIVING_HANDLE_SENDER.into(),
        }));
        expected_transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: RECEIVING_HANDLE_OTHER.into(),
        }));
        assert_eq!(&expected_transaction_data, &transaction_data);

        // Verify that two handles were created in the receiver.
        let (object, guard) = receiver
            .proc
            .lock()
            .handles
            .get(RECEIVING_HANDLE_SENDER.object_index())
            .expect("expected handle not present");
        guard.release(&mut RefCountActions::default_released());
        assert_eq!(object.owner.as_ptr(), OwnedRef::as_ptr(&sender.proc));
        assert_eq!(object.local, binder_object_addr);
        let (object, guard) = receiver
            .proc
            .lock()
            .handles
            .get(RECEIVING_HANDLE_OTHER.object_index())
            .expect("expected handle not present");
        guard.release(&mut RefCountActions::default_released());
        assert_eq!(object.owner.as_ptr(), OwnedRef::as_ptr(&other_proc.proc));
        assert_eq!(object.local, binder_object_addr);
        transaction_state.release(());
    })
    .await;
}

/// Tests that hwbinder's scatter-gather buffer-fix-up implementation is correct.
#[fuchsia::test]
async fn transaction_translate_buffers() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new_current(current_task, &device);

        // Allocate memory in the sender to hold all the buffers that will get submitted to the
        // binder driver.
        let sender_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let mut writer = UserMemoryWriter::new(&current_task, sender_addr);

        // Serialize a string into memory.
        const FOO_STR_LEN: i32 = 3;
        const FOO_STR_PADDED_LEN: u64 = 8;
        let sender_foo_addr = writer.write(b"foo");

        // Pad the next buffer to ensure 8-byte alignment.
        writer.write(&[0; FOO_STR_PADDED_LEN as usize - FOO_STR_LEN as usize]);

        // Serialize a C struct that points to the above string.
        #[repr(C)]
        #[derive(IntoBytes, Immutable)]
        struct Bar {
            foo_str: UserAddress,
            len: i32,
            _padding: u32,
        }
        let sender_bar_addr =
            writer.write_object(&Bar { foo_str: sender_foo_addr, len: FOO_STR_LEN, _padding: 0 });

        // Mark the start of the transaction data.
        let transaction_data_addr = writer.current_address();

        // Write the buffer object representing the C struct `Bar`.
        let sender_buffer0_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_bar_addr.ptr() as u64,
            length: std::mem::size_of::<Bar>() as u64,
            ..binder_buffer_object::default()
        });

        // Write the buffer object representing the "foo" string. Its parent is the C struct `Bar`,
        // which has a pointer to it.
        let sender_buffer1_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_foo_addr.ptr() as u64,
            length: FOO_STR_LEN as u64,
            // Mark this buffer as having a parent who references it. The driver will then read
            // the next two fields.
            flags: BINDER_BUFFER_FLAG_HAS_PARENT,
            // The index in the offsets array of the parent buffer.
            parent: 0,
            // The location in the parent buffer where a pointer to this object needs to be
            // fixed up.
            parent_offset: offset_of!(Bar, foo_str) as u64,
        });

        // Write the offsets array.
        let offsets_addr = writer.current_address();
        writer.write_object(&((sender_buffer0_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_buffer1_addr - transaction_data_addr) as u64));

        let end_data_addr = writer.current_address();

        // Construct the input for the binder driver to process.
        let input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 1 },
                data_size: (offsets_addr - transaction_data_addr) as u64,
                offsets_size: (end_data_addr - offsets_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            // Each buffer size must be rounded up to a multiple of 8 to ensure enough
            // space in the allocated target for 8-byte alignment.
            buffers_size: std::mem::size_of::<Bar>() as u64 + FOO_STR_PADDED_LEN,
        };

        // Perform the translation and copying.
        let (buffers, transaction_state) = device
            .copy_transaction_buffers(
                &sender.context(current_task),
                &mut Vec::new(),
                current_task,
                &receiver.proc,
                &input,
                None,
            )
            .expect("copy_transaction_buffers");
        transaction_state.release(());
        let data_buffer = buffers.data;

        // Read back the translated objects from the receiver's memory.
        let translated_objects = current_task
            .read_objects_to_array::<binder_buffer_object, 2>(UserRef::new(data_buffer.address))
            .expect("read output");

        // Check that the second buffer is the string "foo".
        let foo_addr = UserAddress::from(translated_objects[1].buffer);
        let str = current_task.read_memory_to_array::<3>(foo_addr).expect("read buffer 1");
        assert_eq!(&str, b"foo");

        // Check that the first buffer points to the string "foo".
        let foo_ptr: UserAddress = current_task
            .read_object(UserRef::new(UserAddress::from(translated_objects[0].buffer)))
            .expect("read buffer 0");
        assert_eq!(foo_ptr, foo_addr);
    })
    .await;
}

/// Tests that when the scatter-gather buffer size reported by userspace is too small, we stop
/// processing and fail, instead of skipping a buffer object that doesn't fit.
#[fuchsia::test]
async fn transaction_fails_when_sg_buffer_size_is_too_small() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Allocate memory in the sender to hold all the buffers that will get submitted to the
        // binder driver.
        let sender_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let mut writer = UserMemoryWriter::new(&current_task, sender_addr);

        // Serialize a series of buffers that point to empty data. Each successive buffer is smaller
        // than the last.
        let buffer_objects = [8, 7, 6]
            .iter()
            .map(|size| binder_buffer_object {
                hdr: binder_object_header { type_: BINDER_TYPE_PTR },
                buffer: writer
                    .write(&{
                        let mut data = vec![];
                        data.resize(*size, 0u8);
                        data
                    })
                    .ptr() as u64,
                length: *size as u64,
                ..binder_buffer_object::default()
            })
            .collect::<Vec<_>>();

        // Mark the start of the transaction data.
        let transaction_data_addr = writer.current_address();

        // Write the buffer objects to the transaction payload.
        let offsets = buffer_objects
            .into_iter()
            .map(|buffer_object| {
                (writer.write_object(&buffer_object) - transaction_data_addr) as u64
            })
            .collect::<Vec<_>>();

        // Write the offsets array.
        let offsets_addr = writer.current_address();
        for offset in offsets {
            writer.write_object(&offset);
        }

        let end_data_addr = writer.current_address();

        // Construct the input for the binder driver to process.
        let input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 1 },
                data_size: (offsets_addr - transaction_data_addr) as u64,
                offsets_size: (end_data_addr - offsets_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            // Make the buffers size only fit the first buffer fully (size 8). The remaining space
            // should be 6 bytes, so that the second buffer doesn't fit but the next one does.
            buffers_size: 8 + 6,
        };

        // Perform the translation and copying.
        device
            .copy_transaction_buffers(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &input,
                None,
            )
            .expect_err("copy_transaction_buffers should fail");
    })
    .await;
}

/// Tests that when a scatter-gather buffer refers to a parent that comes *after* it in the
/// object list, the transaction fails.
#[fuchsia::test]
async fn transaction_fails_when_sg_buffer_parent_is_out_of_order() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Allocate memory in the sender to hold all the buffers that will get submitted to the
        // binder driver.
        let sender_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let mut writer = UserMemoryWriter::new(&current_task, sender_addr);

        // Write the data for two buffer objects.
        const BUFFER_DATA_LEN: usize = 8;
        let buf0_addr = writer.write(&[0; BUFFER_DATA_LEN]);
        let buf1_addr = writer.write(&[0; BUFFER_DATA_LEN]);

        // Mark the start of the transaction data.
        let transaction_data_addr = writer.current_address();

        // Write a buffer object that marks a future buffer as its parent.
        let sender_buffer0_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: buf0_addr.ptr() as u64,
            length: BUFFER_DATA_LEN as u64,
            // Mark this buffer as having a parent who references it. The driver will then read
            // the next two fields.
            flags: BINDER_BUFFER_FLAG_HAS_PARENT,
            parent: 0,
            parent_offset: 0,
        });

        // Write a buffer object that acts as the first buffers parent (contains a pointer to the
        // first buffer).
        let sender_buffer1_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: buf1_addr.ptr() as u64,
            length: BUFFER_DATA_LEN as u64,
            ..binder_buffer_object::default()
        });

        // Write the offsets array.
        let offsets_addr = writer.current_address();
        writer.write_object(&((sender_buffer0_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_buffer1_addr - transaction_data_addr) as u64));

        let end_data_addr = writer.current_address();

        // Construct the input for the binder driver to process.
        let input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 1 },
                data_size: (offsets_addr - transaction_data_addr) as u64,
                offsets_size: (end_data_addr - offsets_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            buffers_size: BUFFER_DATA_LEN as u64 * 2,
        };

        // Perform the translation and copying.
        device
            .copy_transaction_buffers(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &input,
                None,
            )
            .expect_err("copy_transaction_buffers should fail");
    })
    .await;
}

#[fuchsia::test]
async fn transaction_translate_fd_array() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Insert a binder object for the receiver, and grab a handle to it in the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Open a file in the sender process that we won't be using. It is there to occupy a file
        // descriptor so that the translation doesn't happen to use the same FDs for receiver and
        // sender, potentially hiding a bug.
        let file = PanickingFile::new_file(&current_task);
        current_task.add_file(file, FdFlags::empty()).unwrap();

        // Open two files in the sender process. These will be sent in the transaction.
        let file1 = PanickingFile::new_file(&current_task);
        let file2 = PanickingFile::new_file(&current_task);
        let files = [file1, file2];
        let sender_fds = files
            .iter()
            .map(|file| current_task.add_file(file.clone(), FdFlags::CLOEXEC).expect("add file"))
            .collect::<Vec<_>>();

        // Ensure that the receiver.task() has no file descriptors.
        assert!(receiver.task().files().get_all_fds().is_empty(), "receiver already has files");

        // Allocate memory in the sender to hold all the buffers that will get submitted to the
        // binder driver.
        let sender_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let mut writer = UserMemoryWriter::new(&current_task, sender_addr);

        // Serialize a simple buffer. This will ensure that the FD array being translated is not at
        // the beginning of the buffer, exercising the offset math.
        let sender_padding_addr = writer.write(&[0; 8]);

        // Serialize a C struct with an fd array.
        #[repr(C)]
        #[derive(IntoBytes, KnownLayout, FromBytes, Immutable)]
        struct Bar {
            len: u32,
            fds: [u32; 2],
            _padding: u32,
        }
        let sender_bar_addr = writer.write_object(&Bar {
            len: 2,
            fds: [sender_fds[0].raw() as u32, sender_fds[1].raw() as u32],
            _padding: 0,
        });

        // Mark the start of the transaction data.
        let transaction_data_addr = writer.current_address();

        // Write the buffer object representing the padding.
        let sender_padding_buffer_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_padding_addr.ptr() as u64,
            length: 8,
            ..binder_buffer_object::default()
        });

        // Write the buffer object representing the C struct `Bar`.
        let sender_buffer_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_bar_addr.ptr() as u64,
            length: std::mem::size_of::<Bar>() as u64,
            ..binder_buffer_object::default()
        });

        // Write the fd array object that tells the kernel where the file descriptors are in the
        // `Bar` buffer.
        let sender_fd_array_addr = writer.write_object(&binder_fd_array_object {
            hdr: binder_object_header { type_: BINDER_TYPE_FDA },
            pad: 0,
            num_fds: sender_fds.len() as u64,
            // The index in the offsets array of the parent buffer.
            parent: 1,
            // The location in the parent buffer where the FDs are, which need to be duped.
            parent_offset: offset_of!(Bar, fds) as u64,
        });

        // Write the offsets array.
        let offsets_addr = writer.current_address();
        writer.write_object(&((sender_padding_buffer_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_buffer_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_fd_array_addr - transaction_data_addr) as u64));

        let end_data_addr = writer.current_address();

        // Construct the input for the binder driver to process.
        let input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                data_size: (offsets_addr - transaction_data_addr) as u64,
                offsets_size: (end_data_addr - offsets_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            buffers_size: std::mem::size_of::<Bar>() as u64 + 8,
        };

        // Perform the translation and copying.
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), input)
            .expect("transaction queued");

        // Get the data buffer out of the receiver's queue.
        let data_buffer = match receiver
            .proc
            .lock()
            .command_queue
            .pop_front()
            .expect("the transaction should be queued on the process")
        {
            QueuedCommand {
                command:
                    Command::Transaction {
                        data: TransactionData { buffers: TransactionBuffers { data, .. }, .. },
                        ..
                    },
                ..
            } => data,
            _ => panic!("unexpected command in process queue"),
        };

        // Start reading from the receiver's memory, which holds the translated transaction.
        let mut reader = UserMemoryCursor::new(
            &*receiver.task().task,
            data_buffer.address,
            data_buffer.length as u64,
        )
        .expect("create memory cursor");

        // Skip the first object, it was only there to pad the next one.
        reader.read_object::<binder_buffer_object>().expect("read padding buffer");

        // Read back the buffer object representing `Bar`.
        let bar_buffer_object =
            reader.read_object::<binder_buffer_object>().expect("read bar buffer object");
        let translated_bar = receiver
            .task()
            .task
            .read_object::<Bar>(UserRef::new(UserAddress::from(bar_buffer_object.buffer)))
            .expect("read Bar");

        // Verify that the fds have been translated.
        let (receiver_file, receiver_fd_flags) = receiver
            .task()
            .files()
            .get_allowing_opath_with_flags(FdNumber::from_raw(translated_bar.fds[0] as i32))
            .expect("FD not found in receiver");
        assert!(
            Arc::ptr_eq(&receiver_file, &files[0]),
            "FD in receiver does not refer to the same file as sender"
        );
        assert_eq!(receiver_fd_flags, FdFlags::CLOEXEC);
        let (receiver_file, receiver_fd_flags) = receiver
            .task()
            .files()
            .get_allowing_opath_with_flags(FdNumber::from_raw(translated_bar.fds[1] as i32))
            .expect("FD not found in receiver");
        assert!(
            Arc::ptr_eq(&receiver_file, &files[1]),
            "FD in receiver does not refer to the same file as sender"
        );
        assert_eq!(receiver_fd_flags, FdFlags::CLOEXEC);

        // Release the buffer in the receiver and verify that the associated FDs have been closed.
        receiver.proc.handle_free_buffer(data_buffer.address).expect("failed to free buffer");
        assert!(
            receiver
                .task()
                .files()
                .get_allowing_opath(FdNumber::from_raw(translated_bar.fds[0] as i32))
                .expect_err("file should be closed")
                == EBADF
        );
        assert!(
            receiver
                .task()
                .files()
                .get_allowing_opath(FdNumber::from_raw(translated_bar.fds[1] as i32))
                .expect_err("file should be closed")
                == EBADF
        );
    })
    .await;
}

#[fuchsia::test]
async fn transaction_receiver_exits_after_getting_fd_array() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Insert a binder object for the receiver, and grab a handle to it in the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Open a file in the sender process that we won't be using. It is there to occupy a file
        // descriptor so that the translation doesn't happen to use the same FDs for receiver and
        // sender, potentially hiding a bug.
        let file = PanickingFile::new_file(&current_task);
        current_task.add_file(file, FdFlags::empty()).unwrap();

        // Open two files in the sender process. These will be sent in the transaction.
        let file1 = PanickingFile::new_file(&current_task);
        let file2 = PanickingFile::new_file(&current_task);
        let files = [file1, file2];
        let sender_fds = files
            .into_iter()
            .map(|file| current_task.add_file(file, FdFlags::CLOEXEC).expect("add file"))
            .collect::<Vec<_>>();

        // Ensure that the receiver.task() has no file descriptors.
        assert!(receiver.task().files().get_all_fds().is_empty(), "receiver already has files");

        // Allocate memory in the sender to hold all the buffers that will get submitted to the
        // binder driver.
        let sender_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let mut writer = UserMemoryWriter::new(&current_task, sender_addr);

        // Serialize a simple buffer. This will ensure that the FD array being translated is not at
        // the beginning of the buffer, exercising the offset math.
        let sender_padding_addr = writer.write(&[0; 8]);

        // Serialize a C struct with an fd array.
        #[repr(C)]
        #[derive(IntoBytes, KnownLayout, FromBytes, Immutable)]
        struct Bar {
            len: u32,
            fds: [u32; 2],
            _padding: u32,
        }
        let sender_bar_addr = writer.write_object(&Bar {
            len: 2,
            fds: [sender_fds[0].raw() as u32, sender_fds[1].raw() as u32],
            _padding: 0,
        });

        // Mark the start of the transaction data.
        let transaction_data_addr = writer.current_address();

        // Write the buffer object representing the padding.
        let sender_padding_buffer_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_padding_addr.ptr() as u64,
            length: 8,
            ..binder_buffer_object::default()
        });

        // Write the buffer object representing the C struct `Bar`.
        let sender_buffer_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_bar_addr.ptr() as u64,
            length: std::mem::size_of::<Bar>() as u64,
            ..binder_buffer_object::default()
        });

        // Write the fd array object that tells the kernel where the file descriptors are in the
        // `Bar` buffer.
        let sender_fd_array_addr = writer.write_object(&binder_fd_array_object {
            hdr: binder_object_header { type_: BINDER_TYPE_FDA },
            pad: 0,
            num_fds: sender_fds.len() as u64,
            // The index in the offsets array of the parent buffer.
            parent: 1,
            // The location in the parent buffer where the FDs are, which need to be duped.
            parent_offset: offset_of!(Bar, fds) as u64,
        });

        // Write the offsets array.
        let offsets_addr = writer.current_address();
        writer.write_object(&((sender_padding_buffer_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_buffer_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_fd_array_addr - transaction_data_addr) as u64));

        let end_data_addr = writer.current_address();

        // Construct the input for the binder driver to process.
        let input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                data_size: (offsets_addr - transaction_data_addr) as u64,
                offsets_size: (end_data_addr - offsets_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            buffers_size: std::mem::size_of::<Bar>() as u64 + 8,
        };

        // Perform the translation and copying.
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), input)
            .expect("transaction queued");
    })
    .await;
}

#[fuchsia::test]
async fn transaction_fd_array_sender_cancels() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Insert a binder object for the receiver, and grab a handle to it in the sender.
        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Open a file in the sender process that we won't be using. It is there to occupy a file
        // descriptor so that the translation doesn't happen to use the same FDs for receiver and
        // sender, potentially hiding a bug.
        let file1 = PanickingFile::new_file(&current_task);
        current_task.add_file(file1, FdFlags::empty()).unwrap();

        // Open two files in the sender process. These will be sent in the transaction.
        let file1 = PanickingFile::new_file(&current_task);
        let file2 = PanickingFile::new_file(&current_task);
        let files = [file1, file2];
        let sender_fds = files
            .into_iter()
            .map(|file| current_task.add_file(file, FdFlags::CLOEXEC).expect("add file"))
            .collect::<Vec<_>>();

        // Ensure that the receiver.task() has no file descriptors.
        assert!(receiver.task().files().get_all_fds().is_empty(), "receiver already has files");

        // Allocate memory in the sender to hold all the buffers that will get submitted to the
        // binder driver.
        let sender_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let mut writer = UserMemoryWriter::new(&current_task, sender_addr);

        // Serialize a simple buffer. This will ensure that the FD array being translated is not at
        // the beginning of the buffer, exercising the offset math.
        let sender_padding_addr = writer.write(&[0; 8]);

        // Serialize a C struct with an fd array.
        #[repr(C)]
        #[derive(IntoBytes, KnownLayout, FromBytes, Immutable)]
        struct Bar {
            len: u32,
            fds: [u32; 2],
            _padding: u32,
        }
        let sender_bar_addr = writer.write_object(&Bar {
            len: 2,
            fds: [sender_fds[0].raw() as u32, sender_fds[1].raw() as u32],
            _padding: 0,
        });

        // Mark the start of the transaction data.
        let transaction_data_addr = writer.current_address();

        // Write the buffer object representing the padding.
        let sender_padding_buffer_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_padding_addr.ptr() as u64,
            length: 8,
            ..binder_buffer_object::default()
        });

        // Write the buffer object representing the C struct `Bar`.
        let sender_buffer_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: sender_bar_addr.ptr() as u64,
            length: std::mem::size_of::<Bar>() as u64,
            ..binder_buffer_object::default()
        });

        // Write the fd array object that tells the kernel where the file descriptors are in the
        // `Bar` buffer.
        let sender_fd_array_addr = writer.write_object(&binder_fd_array_object {
            hdr: binder_object_header { type_: BINDER_TYPE_FDA },
            pad: 0,
            num_fds: sender_fds.len() as u64,
            // The index in the offsets array of the parent buffer.
            parent: 1,
            // The location in the parent buffer where the FDs are, which need to be duped.
            parent_offset: offset_of!(Bar, fds) as u64,
        });

        // Write the offsets array.
        let offsets_addr = writer.current_address();
        writer.write_object(&((sender_padding_buffer_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_buffer_addr - transaction_data_addr) as u64));
        writer.write_object(&((sender_fd_array_addr - transaction_data_addr) as u64));

        let end_data_addr = writer.current_address();

        // Construct the input for the binder driver to process.
        let input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                data_size: (offsets_addr - transaction_data_addr) as u64,
                offsets_size: (end_data_addr - offsets_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            buffers_size: std::mem::size_of::<Bar>() as u64 + 8,
        };

        // Perform the translation and copying.
        let (_, transient_state) = device
            .copy_transaction_buffers(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &input,
                None,
            )
            .expect("copy_transaction_buffers");

        // The receiver should have the fd.
        let fd = transient_state.state.as_ref().unwrap().owned_fds[0];
        assert!(
            receiver.task().files().get_allowing_opath(fd).is_ok(),
            "file should be translated"
        );

        // Release the result, which should close the fds in the receiver.
        transient_state.release(());
        assert!(
            receiver.task().files().get_allowing_opath(fd).expect_err("file should be closed")
                == EBADF
        );
    })
    .await;
}

#[fuchsia::test]
async fn transaction_translation_fails_on_invalid_handle() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        let mut transaction_data = vec![];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: 42,
        }));

        let transaction_ref_error = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &[0 as binder_uintptr_t],
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect_err("translate handles unexpectedly succeeded");

        assert_eq!(transaction_ref_error, TransactionError::Failure(errno!(EINVAL)));
    })
    .await;
}

#[fuchsia::test]
async fn transaction_translation_fails_on_invalid_object_type() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        let mut transaction_data = vec![];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_WEAK_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: 42,
        }));

        let transaction_ref_error = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &[0 as binder_uintptr_t],
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect_err("translate handles unexpectedly succeeded");

        assert_eq!(transaction_ref_error, TransactionError::Malformed(errno!(EINVAL)));
    })
    .await;
}

#[fuchsia::test]
async fn transaction_translation_fails_on_unaligned_object_offset() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        const DATA_PREAMBLE: &[u8; 5] = b"stuff";

        let mut transaction_data = vec![];
        transaction_data.extend(DATA_PREAMBLE);
        let offsets = [transaction_data.len() as binder_uintptr_t];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: 0,
            cookie: 0x100,
            __bindgen_anon_1.binder: 0x10,
        }));

        let transaction_ref_error = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect_err("translate handles unexpectedly succeeded");

        assert_eq!(transaction_ref_error, TransactionError::Malformed(errno!(EINVAL)));
    })
    .await;
}

#[fuchsia::test]
async fn transaction_fails_when_sg_buffer_fixup_offsets_overlap_or_violate_parent_chain() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        let sender_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let mut writer = UserMemoryWriter::new(&current_task, sender_addr);

        const PARENT_LEN: usize = 16;
        const CHILD_LEN: usize = 8;
        let parent_buf_addr = writer.write(&[0; PARENT_LEN]);
        let child0_buf_addr = writer.write(&[0; CHILD_LEN]);
        let child1_buf_addr = writer.write(&[0; CHILD_LEN]);

        // Case 1: Two child BINDER_TYPE_PTR objects fixing up the same parent_offset (0) in
        // parent buffer 0 must be rejected.
        let transaction_data_addr = writer.current_address();
        let obj0_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: parent_buf_addr.ptr() as u64,
            length: PARENT_LEN as u64,
            ..binder_buffer_object::default()
        });
        let obj1_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: child0_buf_addr.ptr() as u64,
            length: CHILD_LEN as u64,
            flags: BINDER_BUFFER_FLAG_HAS_PARENT,
            parent: 0,
            parent_offset: 0,
        });
        let obj2_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: child1_buf_addr.ptr() as u64,
            length: CHILD_LEN as u64,
            flags: BINDER_BUFFER_FLAG_HAS_PARENT,
            parent: 0,
            parent_offset: 0,
        });
        let offsets_addr = writer.current_address();
        writer.write_object(&((obj0_addr - transaction_data_addr) as u64));
        writer.write_object(&((obj1_addr - transaction_data_addr) as u64));
        writer.write_object(&((obj2_addr - transaction_data_addr) as u64));
        let end_data_addr = writer.current_address();

        let input = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 1 },
                data_size: (offsets_addr - transaction_data_addr) as u64,
                offsets_size: (end_data_addr - offsets_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            buffers_size: (PARENT_LEN + CHILD_LEN * 2) as u64,
        };
        assert_eq!(
            device
                .copy_transaction_buffers(
                    &sender.context(current_task),
                    &mut Vec::new(),
                    receiver.task(),
                    &receiver.proc,
                    &input,
                    None,
                )
                .expect_err("overlapping BINDER_TYPE_PTR fixups should fail"),
            TransactionError::Malformed(errno!(EINVAL))
        );

        // Case 2: A BINDER_TYPE_FDA overlapping an already-written BINDER_TYPE_PTR fixup at
        // parent_offset = 0 (or targeting an earlier root buffer after a new root buffer resets
        // the active parent chain) must be rejected.
        let transaction_data2_addr = writer.current_address();
        let p0_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: parent_buf_addr.ptr() as u64,
            length: PARENT_LEN as u64,
            ..binder_buffer_object::default()
        });
        let c0_addr = writer.write_object(&binder_buffer_object {
            hdr: binder_object_header { type_: BINDER_TYPE_PTR },
            buffer: child0_buf_addr.ptr() as u64,
            length: CHILD_LEN as u64,
            flags: BINDER_BUFFER_FLAG_HAS_PARENT,
            parent: 0,
            parent_offset: 0,
        });
        let fda_addr = writer.write_object(&binder_fd_array_object {
            hdr: binder_object_header { type_: BINDER_TYPE_FDA },
            pad: 0,
            num_fds: 1,
            parent: 0,
            parent_offset: 0,
        });
        let offsets2_addr = writer.current_address();
        writer.write_object(&((p0_addr - transaction_data2_addr) as u64));
        writer.write_object(&((c0_addr - transaction_data2_addr) as u64));
        writer.write_object(&((fda_addr - transaction_data2_addr) as u64));
        let end_data2_addr = writer.current_address();

        let input2 = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 1 },
                data_size: (offsets2_addr - transaction_data2_addr) as u64,
                offsets_size: (end_data2_addr - offsets2_addr) as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: transaction_data2_addr.ptr() as u64,
                        offsets: offsets2_addr.ptr() as u64,
                    },
                },
                ..binder_transaction_data::new_zeroed()
            },
            buffers_size: (PARENT_LEN + CHILD_LEN) as u64,
        };
        assert_eq!(
            device
                .copy_transaction_buffers(
                    &sender.context(current_task),
                    &mut Vec::new(),
                    receiver.task(),
                    &receiver.proc,
                    &input2,
                    None,
                )
                .expect_err("BINDER_TYPE_FDA overlapping BINDER_TYPE_PTR should fail"),
            TransactionError::Malformed(errno!(EINVAL))
        );
    })
    .await;
}

#[fuchsia::test]
async fn transaction_drop_references_on_failed_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        let binder_object = LocalBinderObject {
            weak_ref_addr: UserAddress::from(0x0000000000000010),
            strong_ref_addr: UserAddress::from(0x0000000000000100),
        };

        let mut transaction_data = vec![];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: 0,
            cookie: binder_object.strong_ref_addr.ptr() as u64,
            __bindgen_anon_1.binder: binder_object.weak_ref_addr.ptr() as u64,
        }));
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_HANDLE,
            flags: 0,
            cookie: 0,
            __bindgen_anon_1.handle: 42,
        }));

        device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &[
                    0 as binder_uintptr_t,
                    std::mem::size_of::<flat_binder_object>() as binder_uintptr_t,
                ],
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect_err("translate handles unexpectedly succeeded");

        // Ensure that the handle created in the receiving process is not present.
        assert!(
            receiver.proc.lock().handles.get(0).is_none(),
            "handle present when it should have been dropped"
        );
    })
    .await;
}

#[fuchsia::test]
async fn send_fd_in_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        // Open a file in the sender process.
        let file = PanickingFile::new_file(&current_task);
        let sender_fd = current_task.add_file(file.clone(), FdFlags::CLOEXEC).expect("add file");

        // Send the fd in a transaction. `cookie` is set so that we can ensure binder
        // driver doesn't touch them/passes them through.
        let mut transaction_data = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0xdeadbeef,
            cookie: 51,
            __bindgen_anon_1.fd: sender_fd.raw() as u32,
        });
        let offsets = [0];

        let transient_transaction_state = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles");

        // Simulate success by converting the transient state.
        let transaction_state = transient_transaction_state.into_state();

        // The receiver should now have a file.
        let receiver_fd = receiver
            .task()
            .files()
            .get_all_fds()
            .first()
            .cloned()
            .expect("receiver should have FD");

        // The FD should have the same flags.
        assert_eq!(
            receiver.task().files().get_fd_flags_allowing_opath(receiver_fd).expect("get flags"),
            FdFlags::CLOEXEC
        );

        // The FD should point to the same file.
        assert!(
            Arc::ptr_eq(
                &receiver
                    .task()
                    .files()
                    .get_allowing_opath(receiver_fd)
                    .expect("receiver should have FD"),
                &file
            ),
            "FDs from sender and receiver don't point to the same file"
        );

        let (transaction_data_fd_object, _) = binder_fd_object::read_from_prefix(&transaction_data)
            .expect("transaction_data ought be a binder_fd_object");
        assert_eq!(BINDER_TYPE_FD, transaction_data_fd_object.hdr.type_);
        assert_eq!(51, transaction_data_fd_object.cookie);
        // SAFETY: Union read.
        assert_eq!(receiver_fd.raw() as u32, unsafe {
            transaction_data_fd_object.__bindgen_anon_1.fd
        });
        transaction_state.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn send_fd_in_transaction_with_prefetched_files() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        // Open a file in the sender process.
        let file = new_null_file(&current_task, OpenFlags::empty());
        let sender_fd = current_task.add_file(file.clone(), FdFlags::empty()).expect("add file");

        let mut source_files = vec![fbinder::FileHandle {
            handle: file.to_handle(current_task).expect("to_handle"),
            flags: Some(FileFlags::empty()),
            fd: Some(sender_fd.raw()),
            ..Default::default()
        }];

        // Send the fd in a transaction. `cookie` is set so that we can ensure binder
        // driver doesn't touch them/passes them through.
        let mut transaction_data = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0xdeadbeef,
            cookie: 51,
            __bindgen_anon_1.fd: sender_fd.raw() as u32,
        });
        let offsets = [0];

        let transient_transaction_state = device
            .translate_objects(
                &sender.context(current_task),
                &mut source_files,
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles");

        // Simulate success by converting the transient state.
        let transaction_state = transient_transaction_state.into_state();

        // The receiver should now have a file.
        let receiver_fd = receiver
            .task()
            .files()
            .get_all_fds()
            .first()
            .cloned()
            .expect("receiver should have FD");

        let (transaction_data_fd_object, _) = binder_fd_object::read_from_prefix(&transaction_data)
            .expect("transaction_data ought be a binder_fd_object");
        assert_eq!(BINDER_TYPE_FD, transaction_data_fd_object.hdr.type_);
        assert_eq!(51, transaction_data_fd_object.cookie);
        // SAFETY: Union read.
        assert_eq!(receiver_fd.raw() as u32, unsafe {
            transaction_data_fd_object.__bindgen_anon_1.fd
        });
        transaction_state.release(&mut RefCountActions::default_released());
    })
    .await;
}

#[fuchsia::test]
async fn cleanup_fd_in_failed_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        // Open a file in the sender process.
        let file = PanickingFile::new_file(&current_task);
        let sender_fd = current_task.add_file(file, FdFlags::CLOEXEC).expect("add file");

        // Send the fd in a transaction.
        let mut transaction_data = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0xdeadbeef,
            cookie: 0,
            __bindgen_anon_1.fd: sender_fd.raw() as u32,
        });
        let offsets = [0];

        let transaction_state = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles");

        assert!(!receiver.task().files().get_all_fds().is_empty(), "receiver should have a file");

        // Simulate an error, which will release the transaction state.
        transaction_state.release(());

        assert!(
            receiver.task().files().get_all_fds().is_empty(),
            "receiver should not have any files"
        );
    })
    .await;
}

#[fuchsia::test]
async fn cleanup_refs_in_successful_transaction() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);
        let mut receiver_shared_memory = receiver.lock_shared_memory();
        let mut allocations =
            receiver_shared_memory.allocate_buffers(0, 0, 0, 0).expect("allocate buffers");

        const BINDER_OBJECT: LocalBinderObject = LocalBinderObject {
            weak_ref_addr: UserAddress::const_from(0x0000000000000010),
            strong_ref_addr: UserAddress::const_from(0x0000000000000100),
        };

        const DATA_PREAMBLE: &[u8; 8] = b"stuff\0\0\0";

        let mut transaction_data = vec![];
        transaction_data.extend(DATA_PREAMBLE);
        let offsets = [transaction_data.len() as binder_uintptr_t];
        transaction_data.extend(struct_with_union_into_bytes!(flat_binder_object {
            hdr.type_: BINDER_TYPE_BINDER,
            flags: 0,
            cookie: BINDER_OBJECT.strong_ref_addr.ptr() as u64,
            __bindgen_anon_1.binder: BINDER_OBJECT.weak_ref_addr.ptr() as u64,
        }));

        const EXPECTED_HANDLE: Handle = Handle::from_raw(1);

        let transaction_state = device
            .translate_objects(
                &sender.context(current_task),
                &mut Vec::new(),
                receiver.task(),
                &receiver.proc,
                &offsets,
                &mut transaction_data,
                &mut allocations.scatter_gather_buffer,
            )
            .expect("failed to translate handles");

        let (object, guard) = receiver
            .proc
            .lock()
            .handles
            .get(EXPECTED_HANDLE.object_index())
            .expect("expected handle not present");
        guard.release(&mut RefCountActions::default_released());
        object.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire");

        // Verify that a strong acquire command is sent to the sender process (on the same thread
        // that sent the transaction).
        assert_matches!(
            sender.thread.lock().command_queue.commands.front(),
            Some(QueuedCommand { command: Command::AcquireRef(BINDER_OBJECT), .. })
        );
        sender.thread.lock().command_queue.pop_front().unwrap();

        // Simulate a successful transaction by converting the transient state.
        let transaction_state = transaction_state.into_state();
        let mut actions = RefCountActions::default();
        transaction_state.release(&mut actions);
        actions.release(());

        // Verify that a strong release command is sent to the sender process.
        assert_matches!(
            &sender.proc.lock().command_queue.front(),
            Some(QueuedCommand { command: Command::ReleaseRef(BINDER_OBJECT), .. })
        );
    })
    .await;
}

#[fuchsia::test]
async fn copy_transaction_buffers_resolves_prefetched_files_without_shared_memory_lock() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Serve a `UnixDomainSocket` whose handler acquires `receiver.proc.shared_memory` before
        // answering `Query` and `GetEvent`. If `copy_transaction_buffers` held
        // `receiver.proc.shared_memory` across `new_remote_file`, this would ABBA deadlock
        // (b/593131239).
        let (client_end, server_end) =
            fidl::endpoints::create_endpoints::<fbinder::UnixDomainSocketMarker>();
        let receiver_proc = receiver.proc.weak_self.clone();
        let server_thread = std::thread::spawn(move || {
            let mut exec = fuchsia_async::LocalExecutor::default();
            exec.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                let (_local_event, remote_event) = zx::EventPair::create();
                let mut saw_query = false;
                let mut saw_get_event = false;
                while let Some(Ok(req)) = stream.next().await {
                    // Simulate a concurrent Binder transaction targeting `receiver.proc` that
                    // acquires `target_proc.shared_memory`.
                    let proc = receiver_proc.upgrade().expect("receiver proc still alive");
                    let _guard = proc.shared_memory.lock();
                    drop(_guard);
                    match req {
                        fbinder::UnixDomainSocketRequest::Query { responder } => {
                            saw_query = true;
                            let _ = responder
                                .send(fbinder::UnixDomainSocketMarker::PROTOCOL_NAME.as_bytes());
                        }
                        fbinder::UnixDomainSocketRequest::GetEvent { responder, .. } => {
                            saw_get_event = true;
                            let event = remote_event
                                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                .expect("duplicate event");
                            let _ = responder.send(Ok(fbinder::UnixDomainSocketGetEventResponse {
                                event: Some(event),
                                ..Default::default()
                            }));
                            break;
                        }
                        _ => {}
                    }
                }
                assert!(saw_query, "expected Query request");
                assert!(saw_get_event, "expected GetEvent request");
            });
        });

        let data_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        let sender_fd = FdNumber::from_raw(42);
        let transaction_data = struct_with_union_into_bytes!(binder_fd_object {
            hdr.type_: BINDER_TYPE_FD,
            pad_flags: 0,
            cookie: 0,
            __bindgen_anon_1.fd: sender_fd.raw() as u32,
        });
        let offsets_addr = (data_addr
            + current_task
                .write_memory(data_addr, &transaction_data)
                .expect("write transaction data"))
        .unwrap();
        let offsets_data: u64 = 0;
        current_task
            .write_object(UserRef::new(offsets_addr), &offsets_data)
            .expect("write offsets");

        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: 1,
                flags: 0,
                sender_pid: sender.proc.key.id,
                sender_euid: 0,
                target: binder_transaction_data__bindgen_ty_1 { handle: 0 },
                cookie: 0,
                data_size: transaction_data.len() as u64,
                offsets_size: std::mem::size_of::<u64>() as u64,
                data: binder_transaction_data__bindgen_ty_2 {
                    ptr: binder_transaction_data__bindgen_ty_2__bindgen_ty_1 {
                        buffer: data_addr.ptr() as u64,
                        offsets: offsets_addr.ptr() as u64,
                    },
                },
            },
            buffers_size: 0,
        };

        let mut source_files = vec![fbinder::FileHandle {
            handle: Some(client_end.into_channel().into()),
            flags: Some(FileFlags::RIGHT_READABLE | FileFlags::RIGHT_WRITABLE),
            fd: Some(sender_fd.raw()),
            ..Default::default()
        }];

        let (_buffers, transaction_state) = device
            .copy_transaction_buffers(
                &sender.context(current_task),
                &mut source_files,
                receiver.task(),
                &receiver.proc,
                &transaction,
                None,
            )
            .expect("copy_transaction_buffers should not deadlock");

        server_thread.join().expect("server thread panicked");
        assert_eq!(receiver.task().files().get_all_fds().len(), 1);
        transaction_state.into_state().release(&mut RefCountActions::default_released());
    })
    .await;
}
