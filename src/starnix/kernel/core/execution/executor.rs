// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::execution::loop_entry::enter_syscall_loop;
use crate::task::{CurrentTask, DelayedReleaser, ExitStatus, TaskBuilder, ZirconThread};
use anyhow::Error;
use fuchsia_sync::oneshot::{self, Oneshot, Receiver};
use starnix_logging::{log_error, log_warn, set_zx_name};
use starnix_sync::{ExecutorVmarManagerLock, LockDepMutex};
use starnix_uapi::errors::Errno;
use starnix_uapi::{errno, error};
use std::os::unix::thread::JoinHandleExt;
use std::pin::pin;
use std::sync::Arc;
use std::thread::JoinHandle;
use thread_create_vmars::{GrowableVmars, ThreadCreateVmars};

/// Wrapper for `ThreadCreateVmars` to be stored in the kernel expando.
///
/// This is a module-private singleton used to manage VMARs for thread creation.
struct ExecutorVmarManager(LockDepMutex<ThreadCreateVmars, ExecutorVmarManagerLock>);

fn get_thread_create_handles(
    process: zx::sys::zx_handle_t,
    create_vmars: &mut ThreadCreateVmars,
    mut get_vmar: impl FnMut(&mut GrowableVmars) -> Result<Arc<zx::Vmar>, Errno>,
) -> Result<thrd_zx_create_handles, Errno> {
    Ok(thrd_zx_create_handles {
        process,
        machine_stack_vmar: get_vmar(&mut create_vmars.machine_stack)?.raw_handle(),
        security_stack_vmar: get_vmar(&mut create_vmars.security_stack)?.raw_handle(),
        thread_block_vmar: get_vmar(&mut create_vmars.thread_block)?.raw_handle(),
    })
}

pub fn execute_task_with_prerun_result<F, R, G>(
    task_builder: TaskBuilder,
    pre_run: F,
    task_complete: G,
) -> Result<R, Errno>
where
    F: FnOnce(&mut CurrentTask) -> Result<R, Errno> + Send + Sync + 'static,
    R: Send + Sync + 'static,
    G: FnOnce(Result<ExitStatus, Error>) + Send + Sync + 'static,
{
    let mut channel = pin!(Oneshot::<Result<R, Errno>>::new());
    let (sender, receiver) = channel.as_mut().split();
    execute_task(
        task_builder,
        move |current_task| {
            let sender = sender.claim();
            match pre_run(current_task) {
                Err(errno) => {
                    let _ = sender.send(Err(errno.clone()));
                    Err(errno)
                }
                Ok(value) => sender.send(Ok(value)).map_err(|error| {
                    log_error!("Unable to send `pre_run` result: {error:?}");
                    errno!(EINVAL)
                }),
            }
        },
        task_complete,
    )?;
    receiver.recv().map_err(|e| {
        log_error!("Unable to retrieve result from `pre_run`: {e:?}");
        errno!(EINVAL)
    })?
}

pub fn execute_task<F, G>(
    task_builder: TaskBuilder,
    pre_run: F,
    task_complete: G,
) -> Result<(), Errno>
where
    F: FnOnce(&mut CurrentTask) -> Result<(), Errno> + Send + Sync + 'static,
    G: FnOnce(Result<ExitStatus, Error>) + Send + Sync + 'static,
{
    // Set the process handle to the new task's process, so the new thread is spawned in that
    // process.
    let process_handle = task_builder.task.thread_group().process.raw_handle();

    let kernel = task_builder.task.kernel();
    let create_vmars =
        kernel.expando.get_or_init(|| ExecutorVmarManager(ThreadCreateVmars::new().into()));
    let mut create_vmars = create_vmars.0.lock();

    // Reuse the current VMARs without probing them for free space. If one of them is full, thread
    // creation fails with `WouldBlock` and we probe and retry below.
    let handles =
        get_thread_create_handles(process_handle, &mut create_vmars, |vmars| vmars.current());
    let handles = match handles {
        Ok(handles) => handles,
        Err(errno) => {
            std::mem::drop(create_vmars);
            task_builder.release(());
            return Err(errno);
        }
    };

    // SAFETY: thread_set_zx_create_handles only manipulates the handles for the current thread and
    // so there is no possibility of races. The process_handle is only used for diagnostic
    // purposes. The remaining handles are defined by ThreadCreateVmars to not be valid and not
    // destroyed until ThreadCreateVmars is destroyed. As ThreadCreateVmars has a lifetime of the
    // kernel, it will not be destroyed until all threads are terminated, at which point all usages
    // and references to these handles will have ended.
    let old_handles = unsafe { thrd_set_zx_create_handles(handles) };
    scopeguard::defer! {
        // SAFETY: thrd_set_zx_create_handles only manipulates handles for the current thread and
        // so there is no possibility of races. This is resetting to the old values that were
        // present before our previous call to thrd_set_zx_create_handles, which must have been safe
        // to have been set.
        unsafe {
            thrd_set_zx_create_handles(old_handles);
        };
    };

    let ref_task = Arc::clone(&task_builder.task);
    let running_state = ref_task.running_state().unwrap();

    // Spawn the process' thread. Note, the thread ends up executing in the process referred to by
    // `process_handle`.
    let (mut sender, receiver) = oneshot::channel::<(TaskBuilder, F, G)>();
    let mut result = spawn_user_thread(receiver);
    if matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock) {
        // One of the current VMARs is full. Probe for VMARs with free space and retry once.
        let handles =
            get_thread_create_handles(process_handle, &mut create_vmars, |vmars| vmars.probe());
        let handles = match handles {
            Ok(handles) => handles,
            Err(errno) => {
                std::mem::drop(create_vmars);
                task_builder.release(());
                return Err(errno);
            }
        };
        // SAFETY: See above.
        unsafe { thrd_set_zx_create_handles(handles) };
        let receiver;
        (sender, receiver) = oneshot::channel();
        result = spawn_user_thread(receiver);
    }
    let join_handle = match result {
        Ok(handle) => handle,
        Err(e) => {
            std::mem::drop(create_vmars);
            task_builder.release(());
            match e.kind() {
                std::io::ErrorKind::WouldBlock => return error!(EAGAIN),
                other => panic!("unexpected error on thread spawn: {other}"),
            }
        }
    };
    let sender = sender.claim();
    // Drop the VMAR manager lock immediately after thread creation completes to avoid holding
    // the mutex across post-spawn operations (like setting thread roles and handle duplication).
    // Local ownership of `task_builder` guarantees that the task and its VMAR remain valid
    // and safe from destruction or concurrent mutation throughout post-spawn setup.
    std::mem::drop(create_vmars);

    // The process thread spawned successfully. Mark the task as having spawned.
    task_builder.task.write().set_spawned();

    // Update the thread and task information before sending the task_builder to the spawned thread.
    // This will make sure the mapping between linux tid and fuchsia koid is set before trace events
    // are emitted from the linux code.

    // Set the task's thread handle
    let pthread = join_handle.as_pthread_t();
    #[allow(
        clippy::undocumented_unsafe_blocks,
        reason = "Force documented unsafe blocks in Starnix"
    )]
    let raw_thread_handle =
        unsafe { zx::Unowned::<'_, zx::Thread>::from_raw_handle(thrd_get_zx_handle(pthread)) };
    let thread = Arc::new(
        raw_thread_handle
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("must have RIGHT_DUPLICATE on handle we created"),
    );
    // Name the thread here, before its handle is published. From then on, `set_command_name`
    // applies Linux renames to the Zircon thread, so the spawned thread must not name itself:
    // a name set from the new thread could overwrite a rename its creator already applied.
    set_zx_name(thread.as_ref(), USER_THREAD_NAME);
    running_state.thread.set(ZirconThread::new(thread)).expect("thread should only be set once");
    // Now that the task has a thread handle, update the thread's role using the policy configured.
    if let Err(err) = ref_task.sync_scheduler_state_to_role() {
        log_warn!(err:?; "Couldn't update freshly spawned thread's profile.");
    }

    // Record the thread and process ids for tracing after the task_thread is unlocked.
    ref_task.record_pid_koid_mapping();

    // Wait to send the `TaskBuilder` to the spawned thread until we know that it
    // spawned successfully, as we need to ensure the builder is always explicitly
    // released.
    sender
        .send((task_builder, pre_run, task_complete))
        .expect("receiver should not be disconnected because thread spawned successfully");

    Ok(())
}

/// Placeholder Zircon name of a user thread until its task's command name is applied.
const USER_THREAD_NAME: &[u8] = b"user-thread";

/// Spawns the thread that runs a user task. The `TaskBuilder` and callbacks are sent over
/// `receiver` only after the spawn succeeds, so a failed spawn can be retried.
///
/// The thread is spawned without a `std` name, because `std` applies the name from the new thread
/// when it starts. `execute_task` sets the placeholder Zircon name instead.
fn spawn_user_thread<F, G>(
    receiver: Receiver<'static, (TaskBuilder, F, G)>,
) -> std::io::Result<JoinHandle<()>>
where
    F: FnOnce(&mut CurrentTask) -> Result<(), Errno> + Send + Sync + 'static,
    G: FnOnce(Result<ExitStatus, Error>) + Send + Sync + 'static,
{
    std::thread::Builder::new().spawn(move || {
        let _rcu_registration = fuchsia_rcu::register_thread();

        // Note, cross-process shared resources allocated in this function that aren't freed by the
        // Zircon kernel upon thread and/or process termination (like mappings in the shared region)
        // should be freed using the delayed finalizer mechanism and Task drop.
        let (task_builder, pre_run, task_complete) =
            receiver.recv().expect("caller should always send task builder before disconnecting");
        let mut current_task: CurrentTask = task_builder.into();

        let pre_run_result = { pre_run(&mut current_task) };
        if pre_run_result.is_err() {
            // Only log if the pre run didn't exit the task. Otherwise, consider this is expected
            // by the caller.
            if current_task.exit_status().is_none() {
                log_error!("Pre run failed from {pre_run_result:?}. The task will not be run.");
            }

            // Drop the task_complete callback to ensure that the closure isn't holding any
            // releasables.
            std::mem::drop(task_complete);
        } else {
            let exit_status = enter_syscall_loop(&mut current_task);
            current_task.thread_group().mark_task_exiting(&current_task, exit_status.clone());
            task_complete(Ok(exit_status));
        }

        // `release` must be called as the absolute last action on this thread to ensure that
        // any deferred release are done before it.
        current_task.release(());

        // Ensure that no releasables are registered after this point as we unwind the stack.
        DelayedReleaser::finalize();
    })
}

#[repr(C)]
#[derive(Debug)]
pub struct thrd_zx_create_handles {
    pub process: zx::sys::zx_handle_t,
    pub machine_stack_vmar: zx::sys::zx_handle_t,
    pub security_stack_vmar: zx::sys::zx_handle_t,
    pub thread_block_vmar: zx::sys::zx_handle_t,
}
unsafe extern "C" {
    fn thrd_set_zx_create_handles(handles: thrd_zx_create_handles) -> thrd_zx_create_handles;

    // Gets the thread handle underlying a specific thread.
    // In C the 'thread' parameter is thrd_t which on Fuchsia is the same as pthread_t.
    fn thrd_get_zx_handle(thread: u64) -> zx::sys::zx_handle_t;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptrace::StopState;
    use crate::signals::SignalInfo;
    use crate::testing::*;
    use starnix_task_command::TaskCommand;
    use starnix_uapi::signals::{SIGCONT, SIGSTOP};

    #[::fuchsia::test]
    async fn test_spawned_thread_keeps_name_set_by_creator() {
        spawn_kernel_and_run(async |current_task| {
            let child_builder = current_task.clone_task_builder_for_test(0, None);
            let child = Arc::clone(&child_builder.task);
            let renamed = zx::Event::create();
            let renamed_for_child =
                renamed.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate event");
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            execute_task(
                child_builder,
                move |child_task| {
                    renamed_for_child
                        .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE)
                        .expect("wait for rename");
                    let name = fuchsia_runtime::with_thread_self(|thread| thread.get_name())
                        .expect("get thread name");
                    tx.send(name).expect("send thread name");
                    child_task.write().set_exiting(ExitStatus::Exit(0));
                    error!(EHWPOISON)
                },
                |_| {},
            )
            .expect("execute_task");

            // The creator names the thread before publishing its handle.
            let thread = Arc::clone(
                &child.running_state().expect("running state").thread.get().expect("thread").thread,
            );
            assert_eq!(
                thread.get_name().expect("get thread name"),
                zx::Name::new_lossy("user-thread")
            );

            // A rename by the creator, such as `pthread_setname_np` on a new thread, is not
            // overwritten when the spawned thread starts running.
            assert!(child.set_command_name(TaskCommand::new(b"renamed")));
            renamed.signal(zx::Signals::NONE, zx::Signals::USER_0).expect("signal rename");
            assert_eq!(rx.recv().expect("recv thread name"), zx::Name::new_lossy("renamed"));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_block_if_stopped_stop_and_continue() {
        spawn_kernel_and_run(async |task| {
            // The task is not stopped.
            assert!(!task.block_if_stopped());

            // Stop the task.
            task.thread_group()
                .set_stopped(StopState::GroupStopping, Some(SignalInfo::kernel(SIGSTOP)));

            let thread = std::thread::spawn({
                let task = task.weak_task();
                move || {
                    let task = task.upgrade().expect("task must be alive");
                    // Wait for the task to have a waiter.
                    while !task.read().is_blocked() {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }

                    // Continue the task.
                    task.thread_group()
                        .set_stopped(StopState::Waking, Some(SignalInfo::kernel(SIGCONT)));
                }
            });

            // Block until continued.
            assert!(task.block_if_stopped());

            // Join the thread, which will ensure set_stopped terminated.
            thread.join().expect("joined");

            // The task should not be blocked anymore.
            assert!(!task.block_if_stopped());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_block_if_stopped_stop_and_exit() {
        spawn_kernel_and_run(async |task| {
            // The task is neither stopped nor exited.
            assert!(!task.block_if_stopped());

            // Stop the task.
            task.thread_group()
                .set_stopped(StopState::GroupStopping, Some(SignalInfo::kernel(SIGSTOP)));

            let thread = std::thread::spawn({
                let task = task.weak_task();
                move || {
                    let task = task.upgrade().expect("task must be alive");
                    // Wait for the task to have a waiter.
                    while !task.read().is_blocked() {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }

                    // exit the task.
                    task.thread_group().kill(ExitStatus::Exit(1), None);
                }
            });

            // Block until continued.
            assert!(task.block_if_stopped());

            // Join the task, which will ensure thread_group.exit terminated.
            thread.join().expect("joined");

            // The task should not be blocked because it is stopped.
            assert!(!task.block_if_stopped());
        })
        .await;
    }
}
