// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{BinderProcessFixture, register_binder_object};
use crate::binder::BinderDevice;
use crate::objects::{BinderObject, BinderObjectFlags, RefCountActions};
use crate::process::BinderProcess;
use crate::thread::{BinderThread, Command, RegistrationState, TransactionRole};
use starnix_core::execution::execute_task;
use starnix_core::mm::{MemoryAccessorExt, PAGE_SIZE};
use starnix_core::signals::{SignalInfo, send_standard_signal};
use starnix_core::task::{EventHandler, ExitStatus, RoleOverrides, SchedulerManager, Task, Waiter};
use starnix_core::testing::*;
use starnix_task_command::TaskCommand;
use starnix_types::ownership::{OwnedRef, Releasable, Share, TempRef, WeakRef};
use starnix_types::user_buffer::UserBuffer;
use starnix_uapi::signals::SIGUSR1;
use starnix_uapi::user_address::{UserAddress, UserRef};
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    binder_transaction_data, binder_transaction_data__bindgen_ty_1, binder_transaction_data_sg,
    errno, uapi,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, OnceLock, Weak};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

#[fuchsia::test]
async fn test_transaction_known_receiver_from_thread_pool() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let sender = BinderProcessFixture::new_current(current_task, &device);
        let receiver = BinderProcessFixture::new(current_task, &device);

        const OBJECT_ADDR: UserAddress = UserAddress::const_from(0x01);
        let (_, guard) =
            register_binder_object(&receiver.proc, OBJECT_ADDR, (OBJECT_ADDR + 1u64).unwrap());
        let handle = sender
            .proc
            .lock()
            .handles
            .insert_for_transaction(guard, &mut RefCountActions::default_released());

        // Make the receiver thread available for transactions.
        let _fake_waiter = {
            let mut thread_state = receiver.thread.lock();
            thread_state.registration = RegistrationState::Main;
            thread_state.begin_wait()
        };

        // Construct a synchronous transaction to send from the sender to the receiver.
        const FIRST_TRANSACTION_CODE: u32 = 42;
        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                code: FIRST_TRANSACTION_CODE,
                target: binder_transaction_data__bindgen_ty_1 { handle: handle.into() },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Process the transaction
        device
            .handle_transaction(&sender.context(current_task), &mut Vec::new(), transaction)
            .expect("failed to handle the transaction");

        // We're not responding to a request, but we should still pull a thread from the
        // pool and thus know who we are sending to.
        let sender_thread_state = sender.thread.lock();
        let transaction_role =
            sender_thread_state.transactions.last().expect("should have a transaction");
        if let TransactionRole::Sender(sender_info) = transaction_role {
            assert_eq!(sender_info.target_thread_handle, Some(receiver.thread.thread.clone()));
        } else {
            panic!("Expected Sender role, got {:?}", transaction_role);
        }
    })
    .await;
}

#[fuchsia::test]
async fn test_transaction_priority_inheritance_response_propagation() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_a = BinderProcessFixture::new_current(current_task, &device);

        let proc_b = BinderProcessFixture::new_current(current_task, &device);
        let event = proc_b.thread.command_event.clone();
        let event_clone = event.clone();

        let proc_a_thread_handle =
            proc_a.thread.thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();

        let blocked_thread = std::thread::spawn(move || {
            let guard = event_clone.begin_wait();
            tx.send(()).unwrap();
            guard.block_until(Some(&proc_a_thread_handle), zx::MonotonicInstant::INFINITE).unwrap();
        });

        rx.recv().unwrap();
        proc_b.thread.lock().registration = RegistrationState::Main;

        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 0 },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Set proc_b as context manager so we can send a transaction to it.
        let context_manager =
            BinderObject::new_context_manager_marker(&proc_b.proc, BinderObjectFlags::empty());
        *device.context_manager.lock() = Some(context_manager);

        device
            .handle_transaction(&proc_a.context(current_task), &mut Vec::new(), transaction)
            .expect("A sends to B");

        let read_buffer_addr = map_memory(&current_task, UserAddress::default(), *PAGE_SIZE);
        device
            .handle_thread_read(
                &proc_b.context(current_task),
                &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
            )
            .expect("B reads transaction");

        let transaction_b_to_a = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 0 },
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Set proc_a as context manager so we can send a transaction to it.
        let context_manager_a =
            BinderObject::new_context_manager_marker(&proc_a.proc, BinderObjectFlags::empty());
        *device.context_manager.lock() = Some(context_manager_a);

        device
            .handle_transaction(&proc_b.context(current_task), &mut Vec::new(), transaction_b_to_a)
            .expect("B sends to A");

        // proc_b should see that it's replying to proc_a and include this in the Sender
        // information.
        let thread_state = proc_b.thread.lock();
        let role = thread_state.transactions.last().unwrap();
        if let TransactionRole::Sender(sender_info) = role {
            assert_eq!(sender_info.target_thread.as_ref(), Some(&proc_a.thread.tid));
            assert!(sender_info.target_thread_handle.is_some());

            let a_thread_handle = &proc_a.thread.thread;
            let target_handle = sender_info
                .target_thread_handle
                .as_ref()
                .expect("We should have a target thread set");
            assert_eq!(a_thread_handle.koid().unwrap(), target_handle.koid().unwrap());
        } else {
            panic!("Expected Sender role");
        }

        // Clean up the blocked thread.
        event.notify();
        blocked_thread.join().unwrap();
    })
    .await;
}

#[fuchsia::test]
async fn unscheduled_sync_transaction_requeues_pi_to_worker_thread() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_a = BinderProcessFixture::new(current_task, &device);
        let proc_b = BinderProcessFixture::new_current(current_task, &device);

        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 0 },
                code: 42,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        // Set proc_b as context manager so proc_a can send a transaction to it.
        let context_manager =
            BinderObject::new_context_manager_marker(&proc_b.proc, BinderObjectFlags::empty());
        *device.context_manager.lock() = Some(context_manager);

        // 1. proc_a sends synchronous transaction to proc_b (queued on process queue).
        device
            .handle_transaction(&proc_a.context(current_task), &mut Vec::new(), transaction)
            .expect("A sends transaction to B");

        // 2. Simulate proc_a.thread starting to wait for the reply via
        //    `BinderThreadGuard::begin_wait_requeueable`.
        let event = &proc_a.thread.command_event;
        std::thread::scope(|s| {
            let sender_thread = &proc_a.thread;
            let (tx, rx) = std::sync::mpsc::channel();
            s.spawn(move || {
                let guard = sender_thread.lock().begin_wait_requeueable();
                let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                    thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                });
                tx.send(thread_handle).unwrap();
                let _ = guard.block_until(None, zx::MonotonicInstant::INFINITE);
            });
            scopeguard::defer! {
                event.notify();
            }

            // Wait until the sender thread is actively sleeping in the kernel on zx_futex_wait.
            let blocked_thread_handle = rx.recv().unwrap();
            while blocked_thread_handle.info().unwrap().state
                != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            // Verify before requeue that the event has no owner.
            assert_eq!(event.get_owner(), None);

            // 3. proc_b.thread (the worker thread) calls handle_thread_read to dequeue the
            //    transaction from the process queue.
            let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            device
                .handle_thread_read(
                    &proc_b.context(current_task),
                    &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
                )
                .expect("B reads transaction");

            // 4. Verify that Zircon Futex Priority Inheritance ownership was transferred
            //    synchronously to proc_b.thread!
            let worker_koid = proc_b.thread.thread.koid().unwrap();
            assert_eq!(event.get_owner(), Some(worker_koid));
        });
    })
    .await;
}

#[fuchsia::test]
async fn non_requeueable_wait_is_not_requeued_by_worker_thread() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_a = BinderProcessFixture::new(current_task, &device);
        let proc_b = BinderProcessFixture::new_current(current_task, &device);

        let transaction = binder_transaction_data_sg {
            transaction_data: binder_transaction_data {
                target: binder_transaction_data__bindgen_ty_1 { handle: 0 },
                code: 42,
                ..binder_transaction_data::default()
            },
            buffers_size: 0,
        };

        let context_manager =
            BinderObject::new_context_manager_marker(&proc_b.proc, BinderObjectFlags::empty());
        *device.context_manager.lock() = Some(context_manager);

        // End an earlier requeueable wait cycle first to verify requeue eligibility does not
        // leak across wait cycles into a subsequent non-requeueable wait.
        drop(proc_a.thread.lock().begin_wait_requeueable());

        // 1. proc_a sends synchronous transaction to proc_b (queued on process queue).
        device
            .handle_transaction(&proc_a.context(current_task), &mut Vec::new(), transaction)
            .expect("A sends transaction to B");

        // 2. proc_a.thread blocks via non-requeueable `begin_wait()` (e.g. a known-target wait)
        //    while its earlier transaction is still on proc_b's process queue.
        let event = &proc_a.thread.command_event;
        std::thread::scope(|s| {
            let sender_thread = &proc_a.thread;
            let (tx, rx) = std::sync::mpsc::channel();
            s.spawn(move || {
                let guard = sender_thread.lock().begin_wait();
                let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                    thread.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap()
                });
                tx.send(thread_handle).unwrap();
                let _ = guard.block_until(None, zx::MonotonicInstant::INFINITE);
            });
            scopeguard::defer! {
                event.notify();
            }

            let blocked_thread_handle = rx.recv().unwrap();
            while blocked_thread_handle.info().unwrap().state
                != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }

            // 3. proc_b.thread dequeues the transaction from the process queue and calls
            //    `try_assign_owner`, which must be rejected because the wait is not requeueable.
            let read_buffer_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            device
                .handle_thread_read(
                    &proc_b.context(current_task),
                    &UserBuffer { address: read_buffer_addr, length: *PAGE_SIZE as usize },
                )
                .expect("B reads transaction");

            assert_eq!(event.get_owner(), None);
        });
    })
    .await;
}

#[fuchsia::test]
async fn thread_exit_decrements_auxiliary_threads_and_allows_reregistration() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_fixture = BinderProcessFixture::new_current(current_task, &device);
        {
            let mut proc_state = proc_fixture.proc.lock();
            proc_state.max_thread_count = 1;
            proc_fixture
                .thread
                .lock()
                .handle_looper_registration(&mut proc_state, RegistrationState::Main)
                .expect("register main looper");
            assert!(proc_state.should_request_thread(&proc_fixture.thread));
            proc_state.did_request_thread();
        }

        let clone_flags = (starnix_uapi::CLONE_VM
            | starnix_uapi::CLONE_THREAD
            | starnix_uapi::CLONE_SIGHAND
            | starnix_uapi::CLONE_FILES) as u64;
        let aux_task = current_task.clone_task_for_test(clone_flags, None);
        let aux_thread =
            proc_fixture.proc.find_or_register_thread(&aux_task.task).expect("register aux thread");
        {
            let mut proc_state = proc_fixture.proc.lock();
            let mut thread_state = aux_thread.lock();
            thread_state
                .handle_looper_registration(&mut proc_state, RegistrationState::Auxiliary)
                .expect("register auxiliary looper");
        }
        {
            let proc_state = proc_fixture.proc.lock();
            assert_eq!(proc_state.auxiliary_threads_count, 1);
            assert!(!proc_state.should_request_thread(&proc_fixture.thread));
        }
        // The auxiliary thread waits for work, which queues it in `available_threads`, then
        // stops waiting without being popped (e.g. when it is kicked) before exiting.
        let aux_wait = aux_thread.lock().begin_wait();
        drop(aux_wait);
        let first_weak = WeakRef::<BinderThread>::from(&aux_thread);
        aux_thread.release(current_task.kernel());

        // Exiting the auxiliary thread must decrement `auxiliary_threads_count` and remove its
        // entry from `available_threads` so a new auxiliary thread can be requested, and
        // re-registering the same task must allocate a fresh `BinderThread` in `Unregistered`
        // state.
        proc_fixture.proc.unregister_thread(current_task.kernel(), &aux_task.tid);
        assert!(first_weak.upgrade().is_none());
        {
            let proc_state = proc_fixture.proc.lock();
            assert_eq!(proc_state.auxiliary_threads_count, 0);
            assert!(proc_state.should_request_thread(&proc_fixture.thread));
        }

        let reregistered = proc_fixture
            .proc
            .find_or_register_thread(&aux_task.task)
            .expect("re-register aux thread");
        assert_eq!(reregistered.lock().registration, RegistrationState::Unregistered);
        assert!(first_weak.upgrade().is_none());

        reregistered.release(current_task.kernel());
        proc_fixture.proc.unregister_thread(current_task.kernel(), &aux_task.tid);
        aux_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn concurrent_thread_registration_looper_exit_and_kick_all_threads() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let proc_fixture = BinderProcessFixture::new_current(current_task, &device);
        proc_fixture.proc.lock().max_thread_count = 16;

        let clone_flags = (starnix_uapi::CLONE_VM
            | starnix_uapi::CLONE_THREAD
            | starnix_uapi::CLONE_SIGHAND
            | starnix_uapi::CLONE_FILES) as u64;
        let mut worker_tasks = Vec::new();
        for _ in 0..4 {
            worker_tasks.push(current_task.clone_task_for_test(clone_flags, None));
        }

        let barrier = Arc::new(std::sync::Barrier::new(worker_tasks.len() + 1));
        let mut handles = Vec::new();

        for worker_task in &worker_tasks {
            let proc = WeakRef::<BinderProcess>::from(&proc_fixture.proc);
            let task = worker_task.weak_task();
            let kernel = current_task.kernel().clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let proc = proc.upgrade().expect("proc");
                let task = task.upgrade().expect("task");
                barrier.wait();
                for _ in 0..50 {
                    let thread =
                        proc.find_or_register_thread(&task).expect("find_or_register_thread");
                    {
                        let mut proc_state = proc.lock();
                        let mut thread_state = thread.lock();
                        thread_state
                            .handle_looper_registration(
                                &mut proc_state,
                                RegistrationState::Auxiliary,
                            )
                            .expect("register auxiliary looper");
                    }
                    thread.release(&kernel);
                    proc.unregister_thread(&kernel, &task.tid);
                }
            }));
        }

        let kicker_proc = WeakRef::<BinderProcess>::from(&proc_fixture.proc);
        let kicker_barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            let proc = kicker_proc.upgrade().expect("proc");
            kicker_barrier.wait();
            for _ in 0..100 {
                proc.kick_all_threads();
            }
        }));

        for handle in handles {
            handle.join().expect("worker thread panicked");
        }

        assert_eq!(proc_fixture.proc.lock().auxiliary_threads_count, 0);
        for worker_task in worker_tasks {
            worker_task.write().set_exiting(ExitStatus::Exit(0));
        }
    })
    .await;
}

#[fuchsia::test]
async fn enqueue_non_terminal_commands_stale_available_threads_fallback() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let proc = BinderProcessFixture::new(current_task, &device);
        proc.thread.lock().registration = RegistrationState::Main;

        // Populate `available_threads` with both a dead `WeakRef` and a live thread that is
        // not currently blocked in `begin_wait()`. `unregister_thread` removes the thread's
        // entry from `available_threads`, so push `dead_weak` after unregistering it.
        let dead_task = create_task(kernel, "dead_binder_worker");
        let dead_thread =
            proc.proc.find_or_register_thread(&dead_task.task).expect("register dead_thread");
        let dead_weak = dead_thread.weak_self.clone();
        dead_thread.release(kernel);
        proc.proc.unregister_thread(kernel, &dead_task.tid);
        proc.proc.available_threads.push(dead_weak);

        proc.proc.available_threads.push(proc.thread.weak_self.clone());
        assert!(!proc.proc.available_threads.is_empty());
        assert!(!proc.thread.lock().is_available());

        let (obj_1, guard_1) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x400),
            UserAddress::const_from(0x401),
        );
        let (obj_2, guard_2) = register_binder_object(
            &proc.proc,
            UserAddress::const_from(0x410),
            UserAddress::const_from(0x411),
        );
        obj_1.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire 1");
        obj_2.ack_acquire(&mut RefCountActions::default_released()).expect("ack_acquire 2");
        proc.proc.lock().command_queue.clear();
        proc.thread.lock().command_queue.commands.clear();

        let process_poll_waiter = Waiter::new();
        let _process_poll_canceler = proc.proc.process_waiters.wait_async_fd_events(
            &process_poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );
        let thread_poll_waiter = Waiter::new();
        let _thread_poll_canceler = proc.thread.lock().command_queue.wait_async_fd_events(
            &thread_poll_waiter,
            FdEvents::POLLIN,
            EventHandler::None,
        );

        // Releasing the batch pops the stale entries while holding the process lock and falls
        // back directly to `process.command_queue`, waking `process_waiters`.
        let mut actions = RefCountActions::default();
        guard_1.release(&mut actions);
        guard_2.release(&mut actions);
        actions.release(());

        assert!(proc.proc.available_threads.is_empty());
        assert!(proc.thread.lock().command_queue.is_empty());
        assert_eq!(
            thread_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Err(errno!(ETIMEDOUT))
        );
        let mut queued_release_addrs: Vec<_> = proc
            .proc
            .lock()
            .command_queue
            .iter()
            .map(|queued| match queued.command {
                Command::ReleaseRef(local) => local.weak_ref_addr,
                ref other => panic!("unexpected command on process queue: {other:?}"),
            })
            .collect();
        queued_release_addrs.sort();
        assert_eq!(
            queued_release_addrs,
            vec![obj_1.local.weak_ref_addr, obj_2.local.weak_ref_addr]
        );
        assert_eq!(
            process_poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO),
            Ok(())
        );

        dead_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn test_poll_waiter_does_not_absorb_work_wakeup() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new(current_task, &device);

        // A looper thread polls the binder file, as a poll-based server does with epoll.
        let poll_waiter = Waiter::new();
        let _poll_wait_canceler = {
            let mut thread_state = receiver.thread.lock();
            thread_state.registration = RegistrationState::Main;
            thread_state.command_queue.wait_async_fd_events(
                &poll_waiter,
                FdEvents::POLLIN,
                EventHandler::None,
            )
        };

        // Polling is not waiting for work, so the thread must not be available.
        assert!(!receiver.thread.lock().is_available());
        assert!(receiver.proc.available_threads.is_empty());

        // The thread then blocks in `handle_thread_read` while its poll registration is still
        // in place, which makes it available.
        let reader_guard = receiver.thread.lock().begin_wait();
        assert!(receiver.thread.lock().is_available());

        // Work scheduled on the thread must wake the blocked reader, rather than being absorbed
        // by the poll registration.
        assert!(receiver.proc.enqueue_command(Command::DeadBinder(1).into()).is_some());
        assert_eq!(reader_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));

        // The poller is notified of the new command as well.
        assert_eq!(poll_waiter.wait_until(current_task, zx::MonotonicInstant::ZERO), Ok(()));
    })
    .await;
}

#[fuchsia::test]
async fn enqueue_command_skips_dead_available_thread_entries() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new(current_task, &device);

        // Make the receiver thread available; dropping the guard queues it.
        receiver.thread.lock().registration = RegistrationState::Main;
        let reader_guard = receiver.thread.lock().begin_wait();

        // Queue a dead WeakRef on top of the receiver thread. `unregister_thread` removes the
        // entry of the thread that it releases, so queue it once the thread is released.
        let dead_task = create_task(kernel, "dead");
        let dead = receiver.proc.find_or_register_thread(&dead_task.task).expect("register");
        let dead_weak = dead.weak_self.clone();
        dead.release(kernel);
        receiver.proc.unregister_thread(kernel, &dead_task.tid);
        receiver.proc.available_threads.push(dead_weak);

        // The command must skip the dead entry and be delivered to the live thread.
        let target = receiver.proc.enqueue_command(Command::DeadBinder(1).into()).expect("thread");
        assert_eq!(TempRef::as_ptr(&target), OwnedRef::as_ptr(&receiver.thread));
        drop(target);
        assert!(receiver.proc.available_threads.is_empty());
        assert_eq!(reader_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));

        // Queue a live thread that is no longer waiting for work (`begin_wait` not called).
        // `enqueue_command` must skip it, fall back to the process command queue, and leave
        // `available_threads` empty.
        receiver.proc.available_threads.push(receiver.thread.weak_self.clone());
        assert!(receiver.proc.enqueue_command(Command::DeadBinder(2).into()).is_none());
        assert!(receiver.proc.available_threads.is_empty());
        assert_eq!(receiver.proc.lock().command_queue.len(), 1);

        dead_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn enqueue_command_prefers_most_recently_available_thread() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new(current_task, &device);
        // Enqueues a command, and returns the thread that it is delivered to.
        let deliver = |cookie| {
            let thread = receiver.proc.enqueue_command(Command::DeadBinder(cookie).into());
            TempRef::as_ptr(&thread.expect("thread"))
        };

        // The receiver thread becomes available first, then a second thread, which gets the
        // first command.
        receiver.thread.lock().registration = RegistrationState::Main;
        let first_guard = receiver.thread.lock().begin_wait();
        let second_task = create_task(kernel, "second");
        let second = receiver.proc.find_or_register_thread(&second_task.task).expect("register");
        second.lock().registration = RegistrationState::Main;
        let second_guard = second.lock().begin_wait();
        assert_eq!(deliver(1), OwnedRef::as_ptr(&second));
        assert_eq!(second_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));

        // The second thread reads its command and waits again, on top of the receiver thread.
        // Then the receiver thread stops waiting without being popped and without its state
        // being locked, as when its wait is interrupted, and waits again. This queues it on
        // top, once, rather than leaving it below the second thread.
        assert!(second.lock().command_queue.pop_front().is_some());
        let second_guard = second.lock().begin_wait();
        drop(first_guard);
        let first_guard = receiver.thread.lock().begin_wait();
        assert_eq!(deliver(2), OwnedRef::as_ptr(&receiver.thread));
        assert_eq!(deliver(3), OwnedRef::as_ptr(&second));
        assert!(receiver.proc.available_threads.is_empty());
        assert_eq!(first_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));
        assert_eq!(second_guard.block_until(None, zx::MonotonicInstant::ZERO), Ok(()));

        second.release(kernel);
        receiver.proc.unregister_thread(kernel, &second_task.tid);
        second_task.write().set_exiting(ExitStatus::Exit(0));
    })
    .await;
}

#[fuchsia::test]
async fn interrupted_wait_removes_available_thread_entry() {
    spawn_kernel_and_run(async |current_task| {
        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new(current_task, &device);
        receiver.thread.lock().registration = RegistrationState::Main;

        // The receiver thread is queued when it starts waiting for work, and its wait is then
        // interrupted by a pending signal. It must not stay queued, which would make the
        // process look like it has an idle thread.
        send_standard_signal(&receiver.task().task, SignalInfo::kernel(SIGUSR1));
        let address = map_memory(receiver.task(), UserAddress::default(), *PAGE_SIZE);
        let read_buf = UserBuffer { address, length: *PAGE_SIZE as usize };
        assert_eq!(
            device.handle_thread_read(&receiver.context(current_task), &read_buf),
            Err(errno!(EINTR))
        );
        assert!(receiver.proc.available_threads.is_empty());
    })
    .await;
}

#[fuchsia::test]
async fn concurrent_available_threads_push_and_pop() {
    spawn_kernel_and_run(async |current_task| {
        let kernel = current_task.kernel();
        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new(current_task, &device);

        const NUM_PRODUCERS: usize = 4;
        const NUM_CONSUMERS: usize = 4;
        const ITEMS_PER_PRODUCER: usize = 50;
        const TOTAL_ITEMS: usize = NUM_PRODUCERS * ITEMS_PER_PRODUCER;

        let threads: Vec<OwnedRef<BinderThread>> = (0..TOTAL_ITEMS)
            .map(|_| {
                BinderThread::new(
                    &receiver.proc,
                    receiver.thread.tid.clone(),
                    Arc::new(zx::Thread::invalid()),
                )
            })
            .collect();

        let producer_batches: Vec<Vec<WeakRef<BinderThread>>> = threads
            .chunks(ITEMS_PER_PRODUCER)
            .map(|chunk| chunk.iter().map(|t| t.weak_self.clone()).collect())
            .collect();

        let barrier = Arc::new(Barrier::new(NUM_PRODUCERS + NUM_CONSUMERS));
        let remaining = Arc::new(AtomicUsize::new(TOTAL_ITEMS));
        let mut producer_handles = Vec::new();
        let mut consumer_handles = Vec::new();

        for batch in producer_batches {
            let queue = receiver.proc.available_threads.clone();
            let barrier = barrier.clone();
            producer_handles.push(std::thread::spawn(move || {
                barrier.wait();
                for weak_thread in batch {
                    queue.push(weak_thread);
                }
            }));
        }

        for _ in 0..NUM_CONSUMERS {
            let queue = receiver.proc.available_threads.clone();
            let barrier = barrier.clone();
            let remaining = remaining.clone();
            consumer_handles.push(std::thread::spawn(move || {
                let mut popped = Vec::new();
                barrier.wait();
                while remaining.load(Ordering::Acquire) > 0 {
                    if let Some(weak_thread) = queue.pop() {
                        assert!(weak_thread.upgrade().is_some());
                        popped.push(weak_thread.as_ptr() as usize);
                        remaining.fetch_sub(1, Ordering::Release);
                    } else {
                        std::thread::yield_now();
                    }
                }
                popped
            }));
        }

        for handle in producer_handles {
            handle.join().expect("producer thread panicked");
        }
        let mut popped_ptrs = Vec::new();
        for handle in consumer_handles {
            popped_ptrs.extend(handle.join().expect("consumer thread panicked"));
        }

        assert!(receiver.proc.available_threads.is_empty());
        assert!(receiver.proc.available_threads.pop().is_none());

        let mut expected_ptrs: Vec<usize> =
            threads.iter().map(|t| t.weak_self.as_ptr() as usize).collect();
        expected_ptrs.sort_unstable();
        popped_ptrs.sort_unstable();
        assert_eq!(popped_ptrs, expected_ptrs);

        for thread in threads {
            thread.release(kernel);
        }
    })
    .await;
}

/// Reproduces the multi-threaded Binder `available_threads` contention pattern where
/// looper threads repeatedly push themselves onto `available_threads` via interrupted
/// `BC_DEAD_BINDER_DONE` + `BINDER_GET_EXTENDED_ERROR` write/read cycles while unlocked
/// `BC_CLEAR_DEATH_NOTIFICATION` readers and futex-synchronized popper waves concurrently
/// drain `available_threads`, verifying that pusher progress never livelocks.
#[fuchsia::test]
async fn available_threads_push_pop_wave_does_not_livelock() {
    #[repr(C, packed)]
    #[derive(Copy, Clone, IntoBytes, FromBytes, Immutable, KnownLayout)]
    struct BcClearDeathPkt {
        cmd: u32,
        handle: u32,
        cookie: u64,
    }

    #[repr(C, packed)]
    #[derive(Copy, Clone, IntoBytes, FromBytes, Immutable, KnownLayout)]
    struct BcDeadBinderDonePkt {
        cmd: u32,
        cookie: u64,
    }

    const NUM_PUSHERS: usize = 10;
    const MIN_POPPERS: usize = 6;
    const NUM_SIGNALERS: usize = 2;
    const WAVE_US: u64 = 20;
    const BURST_POPS: usize = 2;
    const MAX_BURST_POPS: usize = 16;
    const TOTAL_TICKS: usize = 80;
    const STALL_THRESHOLD_TICKS: usize = 10;
    const TICK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);
    const CLEAR_DEATH_READ_BUF_SIZE: u64 = 12;
    const PUSHER_READ_BUF_SIZE: u64 = 4096;
    const BWR_OFFSET: u64 = 0;
    const EE_OFFSET: u64 = 64;
    const WRITE_BUF_OFFSET: u64 = 128;
    const READ_BUF_OFFSET: u64 = 512;

    let num_cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let num_poppers = (num_cpus + 2).max(MIN_POPPERS);

    let mut role_overrides = RoleOverrides::new();
    role_overrides.add("fuchsia.memory-monitor.main").threads(["Blocking Thread"]);
    role_overrides.add("fuchsia.scenic.main").threads(["RenderThread"]);
    role_overrides.add("fuchsia.devices.usb.drivers.xhci.interrupter").threads(["signaler_wave"]);
    role_overrides.add("fuchsia.memory-monitor.main").threads(["signaler_spin"]);
    role_overrides.add("fuchsia.devices.usb.drivers.xhci.interrupter").threads(["watchdog"]);
    role_overrides.add("fuchsia.cobalt.main").threads(["demoted"]);
    role_overrides.add("fuchsia.async.loop");
    let scheduler = SchedulerManager::new(role_overrides.build().expect("build role overrides"));

    spawn_kernel_with_scheduler_and_run_sync(scheduler, move |current_task| {
        current_task.thread_group().write().did_exec = true;
        current_task.set_command_name(TaskCommand::new(b"watchdog"));
        let _ = current_task.sync_scheduler_state_to_role();

        let device = BinderDevice::default();
        let receiver = BinderProcessFixture::new_current(current_task, &device);

        let stop = Arc::new(AtomicBool::new(false));
        let pushes = Arc::new(AtomicUsize::new(0));
        let pops = Arc::new(AtomicUsize::new(0));
        let wake_epoch = Arc::new(zx::Futex::new(0));
        let sig_loops: Arc<[AtomicUsize; NUM_SIGNALERS]> =
            Arc::new(std::array::from_fn(|_| AtomicUsize::new(0)));
        let pusher_tasks: Arc<[OnceLock<Weak<Task>>; NUM_PUSHERS]> =
            Arc::new(std::array::from_fn(|_| OnceLock::new()));
        let popper_tasks: Arc<Vec<OnceLock<Weak<Task>>>> =
            Arc::new((0..num_poppers).map(|_| OnceLock::new()).collect());
        let start_barrier =
            Arc::new(Barrier::new(1 + NUM_SIGNALERS + NUM_PUSHERS + num_poppers));

        let clone_flags = (uapi::CLONE_VM
            | uapi::CLONE_FS
            | uapi::CLONE_FILES
            | uapi::CLONE_SIGHAND
            | uapi::CLONE_THREAD) as u64;
        let mut worker_done_rxs =
            Vec::with_capacity(NUM_SIGNALERS + NUM_PUSHERS + num_poppers);

        for idx in 0..NUM_SIGNALERS {
            let task_builder = current_task
                .clone_task(
                    clone_flags,
                    None,
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
                .expect("clone signaler task");
            let stop = stop.clone();
            let wake_epoch = wake_epoch.clone();
            let sig_loops = sig_loops.clone();
            let pusher_tasks = pusher_tasks.clone();
            let start_barrier = start_barrier.clone();
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
            worker_done_rxs.push(done_rx);

            execute_task(
                task_builder,
                move |worker_task| {
                    let role_cmd = if idx == 0 {
                        TaskCommand::new(b"signaler_wave")
                    } else {
                        TaskCommand::new(b"signaler_spin")
                    };
                    worker_task.set_command_name(role_cmd);
                    let _ = worker_task.sync_scheduler_state_to_role();

                    start_barrier.wait();
                    while !stop.load(Ordering::Relaxed) {
                        sig_loops[idx].fetch_add(1, Ordering::Relaxed);
                        if idx == 0 {
                            wake_epoch.fetch_add(1, Ordering::Release);
                            wake_epoch.wake_all();
                            if WAVE_US > 0 {
                                std::thread::sleep(std::time::Duration::from_micros(WAVE_US));
                            }
                        } else {
                            for slot in pusher_tasks.iter() {
                                if let Some(task) = slot.get().and_then(Weak::upgrade) {
                                    task.read().wake();
                                }
                            }
                            std::thread::yield_now();
                        }
                    }
                    wake_epoch.fetch_add(1, Ordering::Release);
                    wake_epoch.wake_all();

                    worker_task.write().set_exiting(ExitStatus::Exit(0));
                    let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup thread")
                    });
                    done_tx.send(thread_handle).expect("send signaler done");
                    Err(errno!(EHWPOISON))
                },
                |_| {},
            )
            .expect("execute signaler task");
        }

        for idx in 0..NUM_PUSHERS {
            let base_addr = map_memory(current_task, UserAddress::default(), 2 * *PAGE_SIZE);
            let task_builder = current_task
                .clone_task(
                    clone_flags,
                    None,
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
                .expect("clone pusher task");
            let device = device.clone();
            let proc = OwnedRef::share(&receiver.proc);
            let stop = stop.clone();
            let pushes = pushes.clone();
            let pops = pops.clone();
            let pusher_tasks = pusher_tasks.clone();
            let start_barrier = start_barrier.clone();
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
            worker_done_rxs.push(done_rx);

            execute_task(
                task_builder,
                move |worker_task| {
                    worker_task.set_command_name(TaskCommand::new(b"Blocking Thread"));
                    let _ = worker_task.sync_scheduler_state_to_role();

                    let bwr_addr = (base_addr + BWR_OFFSET).expect("bwr_addr");
                    let ee_addr = (base_addr + EE_OFFSET).expect("ee_addr");
                    let write_buf_addr =
                        (base_addr + WRITE_BUF_OFFSET).expect("write_buf_addr");
                    let read_buf_addr = (base_addr + READ_BUF_OFFSET).expect("read_buf_addr");
                    let bwr_ref = UserRef::<uapi::binder_write_read>::new(bwr_addr);

                    let enter_cmd: u32 = uapi::binder_driver_command_protocol_BC_ENTER_LOOPER;
                    worker_task
                        .write_object(UserRef::<u32>::new(write_buf_addr), &enter_cmd)
                        .expect("write BC_ENTER_LOOPER");
                    let enter_bwr = uapi::binder_write_read {
                        write_size: std::mem::size_of::<u32>() as u64,
                        write_consumed: 0,
                        write_buffer: write_buf_addr.ptr() as u64,
                        read_size: 0,
                        read_consumed: 0,
                        read_buffer: 0,
                    };
                    worker_task
                        .write_object(bwr_ref, &enter_bwr)
                        .expect("write enter_looper bwr");
                    device
                        .ioctl(
                            worker_task,
                            &proc,
                            None,
                            uapi::BINDER_WRITE_READ,
                            bwr_addr.into(),
                            Vec::new(),
                        )
                        .expect("enter_looper ioctl");

                    if (idx % 3) != 2 {
                        let pkt = BcDeadBinderDonePkt {
                            cmd: uapi::binder_driver_command_protocol_BC_DEAD_BINDER_DONE,
                            cookie: 0,
                        };
                        worker_task
                            .write_object(
                                UserRef::<BcDeadBinderDonePkt>::new(write_buf_addr),
                                &pkt,
                            )
                            .expect("write BC_DEAD_BINDER_DONE");
                    } else {
                        let pkt = BcClearDeathPkt {
                            cmd:
                                uapi::binder_driver_command_protocol_BC_CLEAR_DEATH_NOTIFICATION,
                            handle: 0,
                            cookie: 0,
                        };
                        worker_task
                            .write_object(
                                UserRef::<BcClearDeathPkt>::new(write_buf_addr),
                                &pkt,
                            )
                            .expect("write BC_CLEAR_DEATH_NOTIFICATION");
                    }

                    let _ = pusher_tasks[idx].set(Arc::downgrade(&worker_task.task));
                    send_standard_signal(&worker_task.task, SignalInfo::kernel(SIGUSR1));
                    start_barrier.wait();

                    while !stop.load(Ordering::Relaxed) {
                        if (idx % 3) != 2 {
                            loop {
                                let bwr = uapi::binder_write_read {
                                    write_size: std::mem::size_of::<BcDeadBinderDonePkt>()
                                        as u64,
                                    write_consumed: 0,
                                    write_buffer: write_buf_addr.ptr() as u64,
                                    read_size: PUSHER_READ_BUF_SIZE,
                                    read_consumed: 0,
                                    read_buffer: read_buf_addr.ptr() as u64,
                                };
                                worker_task.write_object(bwr_ref, &bwr).expect("write push bwr");
                                let _ = device.ioctl(
                                    worker_task,
                                    &proc,
                                    None,
                                    uapi::BINDER_WRITE_READ,
                                    bwr_addr.into(),
                                    Vec::new(),
                                );
                                let out =
                                    worker_task.read_object(bwr_ref).expect("read push bwr");
                                if out.read_consumed == 0 || stop.load(Ordering::Relaxed) {
                                    break;
                                }
                            }
                            let _ = device.ioctl(
                                worker_task,
                                &proc,
                                None,
                                uapi::BINDER_GET_EXTENDED_ERROR,
                                ee_addr.into(),
                                Vec::new(),
                            );
                            pushes.fetch_add(1, Ordering::Relaxed);
                        } else {
                            let bwr = uapi::binder_write_read {
                                write_size: std::mem::size_of::<BcClearDeathPkt>() as u64,
                                write_consumed: 0,
                                write_buffer: write_buf_addr.ptr() as u64,
                                read_size: CLEAR_DEATH_READ_BUF_SIZE,
                                read_consumed: 0,
                                read_buffer: read_buf_addr.ptr() as u64,
                            };
                            worker_task
                                .write_object(bwr_ref, &bwr)
                                .expect("write pop_and_wake bwr");
                            let _ = device.ioctl(
                                worker_task,
                                &proc,
                                None,
                                uapi::BINDER_WRITE_READ,
                                bwr_addr.into(),
                                Vec::new(),
                            );
                            pops.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    proc.unregister_thread(worker_task.kernel(), &worker_task.tid);
                    proc.release(worker_task.kernel());
                    worker_task.write().set_exiting(ExitStatus::Exit(0));
                    let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup thread")
                    });
                    done_tx.send(thread_handle).expect("send pusher done");
                    Err(errno!(EHWPOISON))
                },
                |_| {},
            )
            .expect("execute pusher task");
        }

        for idx in 0..num_poppers {
            let base_addr = map_memory(current_task, UserAddress::default(), *PAGE_SIZE);
            let task_builder = current_task
                .clone_task(
                    clone_flags,
                    None,
                    UserRef::default(),
                    UserRef::default(),
                    UserRef::default(),
                )
                .expect("clone popper task");
            let device = device.clone();
            let proc = OwnedRef::share(&receiver.proc);
            let stop = stop.clone();
            let pops = pops.clone();
            let wake_epoch = wake_epoch.clone();
            let popper_tasks = popper_tasks.clone();
            let start_barrier = start_barrier.clone();
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
            worker_done_rxs.push(done_rx);

            execute_task(
                task_builder,
                move |worker_task| {
                    worker_task.set_command_name(TaskCommand::new(b"RenderThread"));
                    let _ = worker_task.sync_scheduler_state_to_role();
                    let _ = popper_tasks[idx].set(Arc::downgrade(&worker_task.task));

                    let bwr_addr = (base_addr + BWR_OFFSET).expect("bwr_addr");
                    let write_buf_addr =
                        (base_addr + WRITE_BUF_OFFSET).expect("write_buf_addr");
                    let bwr_ref = UserRef::<uapi::binder_write_read>::new(bwr_addr);

                    let write_pkts: [BcClearDeathPkt; MAX_BURST_POPS] =
                        std::array::from_fn(|i| BcClearDeathPkt {
                            cmd:
                                uapi::binder_driver_command_protocol_BC_CLEAR_DEATH_NOTIFICATION,
                            handle: 0,
                            cookie: i as u64,
                        });
                    worker_task
                        .write_object(
                            UserRef::<[BcClearDeathPkt; MAX_BURST_POPS]>::new(write_buf_addr),
                            &write_pkts,
                        )
                        .expect("write popper packets");

                    start_barrier.wait();

                    let mut last_epoch = wake_epoch.load(Ordering::Acquire);
                    while !stop.load(Ordering::Relaxed) {
                        let cur_epoch = wake_epoch.load(Ordering::Acquire);
                        if cur_epoch == last_epoch {
                            let _ =
                                wake_epoch.wait(cur_epoch, None, zx::MonotonicInstant::INFINITE);
                            continue;
                        }
                        last_epoch = cur_epoch;
                        for _ in 0..BURST_POPS {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            let count = 1usize.min(MAX_BURST_POPS);
                            let bwr = uapi::binder_write_read {
                                write_size: (count * std::mem::size_of::<BcClearDeathPkt>())
                                    as u64,
                                write_consumed: 0,
                                write_buffer: write_buf_addr.ptr() as u64,
                                read_size: 0,
                                read_consumed: 0,
                                read_buffer: 0,
                            };
                            worker_task
                                .write_object(bwr_ref, &bwr)
                                .expect("write pop_write_only bwr");
                            let _ = device.ioctl(
                                worker_task,
                                &proc,
                                None,
                                uapi::BINDER_WRITE_READ,
                                bwr_addr.into(),
                                Vec::new(),
                            );
                            pops.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    proc.unregister_thread(worker_task.kernel(), &worker_task.tid);
                    proc.release(worker_task.kernel());
                    worker_task.write().set_exiting(ExitStatus::Exit(0));
                    let thread_handle = fuchsia_runtime::with_thread_self(|thread| {
                        thread.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("dup thread")
                    });
                    done_tx.send(thread_handle).expect("send popper done");
                    Err(errno!(EHWPOISON))
                },
                |_| {},
            )
            .expect("execute popper task");
        }

        start_barrier.wait();

        let mut last_pushes = 0;
        let mut last_pops = 0;
        let mut stalled_ticks = 0;
        let mut livelock_detected = false;

        for _tick in 1..=TOTAL_TICKS {
            std::thread::sleep(TICK_INTERVAL);
            let cur_pushes = pushes.load(Ordering::Relaxed);
            let cur_pops = pops.load(Ordering::Relaxed);
            if cur_pushes == last_pushes && cur_pushes > 0 {
                stalled_ticks += 1;
                if stalled_ticks == STALL_THRESHOLD_TICKS {
                    livelock_detected = true;
                    break;
                }
            } else {
                stalled_ticks = 0;
            }
            last_pushes = cur_pushes;
            last_pops = cur_pops;
        }

        stop.store(true, Ordering::Release);
        if livelock_detected {
            // Rescue livelocked popper threads by demoting their scheduler role to
            // `fuchsia.cobalt.main` (Fair priority 0) so preempted pusher threads can complete
            // in-flight queue operations and all worker threads can terminate cleanly.
            for slot in popper_tasks.iter() {
                if let Some(task) = slot.get().and_then(Weak::upgrade) {
                    task.set_command_name(TaskCommand::new(b"demoted"));
                    let _ = task.sync_scheduler_state_to_role();
                }
            }
        }
        wake_epoch.fetch_add(1, Ordering::Release);
        wake_epoch.wake_all();
        receiver.proc.lock().closed = true;
        receiver.proc.kick_all_threads();
        for slot in pusher_tasks.iter() {
            if let Some(task) = slot.get().and_then(Weak::upgrade) {
                send_standard_signal(&task, SignalInfo::kernel(SIGUSR1));
            }
        }

        for done_rx in worker_done_rxs {
            let thread_handle: zx::Thread = done_rx.recv().expect("worker task finished");
            thread_handle
                .wait_one(zx::Signals::THREAD_TERMINATED, zx::MonotonicInstant::INFINITE)
                .expect("wait worker thread terminated");
        }

        assert!(
            !livelock_detected,
            "livelock detected: pushes stalled at {last_pushes} (pops={last_pops}, wake_epoch={}, sig_loops=({}, {}))",
            wake_epoch.load(Ordering::Relaxed),
            sig_loops[0].load(Ordering::Relaxed),
            sig_loops[1].load(Ordering::Relaxed),
        );
        assert!(
            pushes.load(Ordering::Relaxed) > 0,
            "expected pusher threads to make progress"
        );
        assert!(
            pops.load(Ordering::Relaxed) > 0,
            "expected popper threads to make progress"
        );
    })
    .await;
}
