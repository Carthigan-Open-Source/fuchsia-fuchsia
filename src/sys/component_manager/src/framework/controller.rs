// Copyright 2023 The Fuchsia Authors. All rights reserved>.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::model::actions::StopAction;
use crate::model::component::{
    ExtendedInstance, IncomingCapabilities, StartReason, WeakComponentInstance,
};
use ::runner::component::StopInfo;
use cm_types::FLAGS_MAX_POSSIBLE_RIGHTS;
use errors::OpenExposedDirError;
use fidl::endpoints::{ProtocolMarker, RequestStream};
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_trace::{self as trace, duration, instant};
use futures::prelude::*;
use log::{error, warn};
use routing::component_instance::ComponentInstanceInterface;
use vfs::directory::entry::OpenRequest;
use vfs::{Path, ToObjectRequest};

pub async fn run_controller(
    weak_component_instance: WeakComponentInstance,
    stream: fcomponent::ControllerRequestStream,
) {
    if let Err(err) = serve_controller(weak_component_instance, stream).await {
        warn!(err:%; "Error serving {}", fcomponent::ControllerMarker::DEBUG_NAME);
    }
}

pub async fn serve_controller(
    weak_component_instance: WeakComponentInstance,
    mut stream: fcomponent::ControllerRequestStream,
) -> Result<(), fidl::Error> {
    while let Some(request) = stream.try_next().await? {
        match request {
            fcomponent::ControllerRequest::Start { args, execution_controller, responder } => {
                duration!("component_manager", "Controller.Start");
                let Ok(component) = weak_component_instance.upgrade() else {
                    // If the component doesn't exist anymore, then the execution scope we're
                    // scheduled in is being torn down and our task will end momentarily. To not
                    // race with that, let's preemptively wrap things up here and close the
                    // channel.
                    return Ok(());
                };
                let res: Result<(), fcomponent::Error> = async {
                    // `start_exclusive` checks this too, but checking it first avoids setting up
                    // an execution controller that would just be discarded.
                    if component.is_started().await {
                        return Err(fcomponent::Error::InstanceAlreadyStarted);
                    }
                    let execution_controller_stream = execution_controller.into_stream();
                    let control_handle = execution_controller_stream.control_handle();
                    let execution_controller = ExecutionControllerTask {
                        _task: fasync::Task::spawn(execution_controller_task(
                            weak_component_instance.clone(),
                            execution_controller_stream,
                        )),
                        control_handle,
                        stop_payload: None,
                    };
                    let incoming = IncomingCapabilities::from_start_child_args(
                        component.context.remote_capabilities(),
                        args,
                    )?;

                    // If something else (such as a capability being opened) starts the component
                    // first, this fails with `InstanceAlreadyStarted` instead of silently
                    // discarding `args` and `execution_controller`.
                    if let Err(err) = component
                        .start_exclusive(
                            &StartReason::Controller,
                            Some(execution_controller),
                            incoming,
                        )
                        .await
                    {
                        warn!(err:%; "failed to start component");
                        return Err(err.into());
                    }
                    Ok(())
                }
                .await;
                let result = format!("{res:?}");
                responder.send(res)?;
                instant!(
                    c"component_manager", c"Controller.Start/Result", trace::Scope::Process,
                    "result" => result.as_str());
            }
            fcomponent::ControllerRequest::IsStarted { responder } => {
                let Ok(component) = weak_component_instance.upgrade() else {
                    // If the component doesn't exist anymore, then the execution scope we're
                    // scheduled in is being torn down and our task will end momentarily. To not
                    // race with that, let's preemptively wrap things up here and close the
                    // channel.
                    return Ok(());
                };
                responder.send(Ok(component.is_started().await))?;
            }
            fcomponent::ControllerRequest::OpenExposedDir { exposed_dir, responder } => {
                let Ok(component) = weak_component_instance.upgrade() else {
                    // If the component doesn't exist anymore, then the execution scope we're
                    // scheduled in is being torn down and our task will end momentarily. To not
                    // race with that, let's preemptively wrap things up here and close the
                    // channel.
                    return Ok(());
                };
                let response = async {
                    // Resolve child in order to instantiate exposed_dir.
                    component.resolve().await.map_err(|e| {
                        warn!("resolve failed for component {}: {}", component.moniker, e);
                        fcomponent::Error::InstanceCannotResolve
                    })?;
                    // We request the maximum possible rights from the parent directory connection.
                    let flags = FLAGS_MAX_POSSIBLE_RIGHTS | fio::Flags::PROTOCOL_DIRECTORY;
                    let mut object_request = flags.to_object_request(exposed_dir);
                    component
                        .open_exposed(OpenRequest::new(
                            component.execution_scope.clone(),
                            flags,
                            Path::dot(),
                            &mut object_request,
                        ))
                        .await
                        .map_err(|error| match error {
                            OpenExposedDirError::InstanceDestroyed
                            | OpenExposedDirError::InstanceNotResolved => {
                                fcomponent::Error::InstanceDied
                            }
                            OpenExposedDirError::Open(_) => fcomponent::Error::Internal,
                        })?;
                    Ok(())
                }
                .await;
                responder.send(response)?;
            }
            fcomponent::ControllerRequest::GetOutputDictionary { responder } => {
                let Ok(component) = weak_component_instance.upgrade() else {
                    // If the component doesn't exist anymore, then the execution scope we're
                    // scheduled in is being torn down and our task will end momentarily. To not
                    // race with that, let's preemptively wrap things up here and close the
                    // channel.
                    return Ok(());
                };
                let res = async {
                    let resolved = component
                        .lock_resolved_state()
                        .await
                        .map_err(|_| fcomponent::Error::InstanceCannotResolve)?;
                    let exposed_dict =
                        resolved.get_exposed_dict(component.as_weak().into()).await.clone();
                    let (e1, e2) = zx::EventPair::create();
                    component
                        .context
                        .remote_capabilities()
                        .store(e1, exposed_dict)
                        .expect("we used a valid handle");
                    Ok(e2)
                }
                .await;
                responder.send(res)?;
            }
            fcomponent::ControllerRequest::Destroy { responder } => {
                let res = (|| {
                    let Ok(component) = weak_component_instance.upgrade() else {
                        return Ok(None);
                    };
                    let Ok(ext_parent) = component.parent.upgrade() else {
                        return Ok(None);
                    };
                    let parent;
                    match ext_parent {
                        ExtendedInstance::AboveRoot(_) => {
                            // This is the root component, which can't be destroyed
                            return Err(fcomponent::Error::AccessDenied);
                        }
                        ExtendedInstance::Component(p) => {
                            parent = p;
                        }
                    }
                    let moniker = component.moniker.clone();
                    if let None = moniker
                        .leaf()
                        .expect("we already checked this is not the root component")
                        .collection()
                    {
                        // Disallow destruction of static children
                        return Err(fcomponent::Error::AccessDenied);
                    }
                    Ok(Some((parent, moniker)))
                })();
                let (parent, moniker) = match res {
                    Ok(Some(v)) => v,
                    Ok(None) => {
                        // Already destroyed.
                        responder.send(Ok(()))?;
                        continue;
                    }
                    Err(e) => {
                        responder.send(Err(e))?;
                        continue;
                    }
                };
                parent.execution_scope.clone().spawn(async move {
                    let child_name =
                        moniker.leaf().expect("we already checked this is not the root component");
                    match parent.remove_dynamic_child(&child_name).await {
                        Ok(()) => {
                            _ = responder.send(Ok(()));
                        }
                        Err(err) => {
                            warn!(err:%, moniker:%;
                                  "Controller/Destroy: component destruction unexpectedly failed");
                            _ = responder.send(Err(fcomponent::Error::Internal));
                        }
                    }
                });
            }
            fcomponent::ControllerRequest::_UnknownMethod { ordinal, .. } => {
                warn!(ordinal:%; "fuchsia.component/Controller received unknown method");
            }
        }
    }
    Ok(())
}

async fn execution_controller_task(
    weak_component_instance: WeakComponentInstance,
    mut stream: fcomponent::ExecutionControllerRequestStream,
) {
    while let Ok(Some(request)) = stream.try_next().await {
        match request {
            fcomponent::ExecutionControllerRequest::Stop { control_handle: _ } => {
                let component = weak_component_instance.upgrade();
                if component.is_err() {
                    return;
                }
                component.unwrap().actions().register_no_wait(StopAction::new(false)).await;
            }
            fcomponent::ExecutionControllerRequest::_UnknownMethod { ordinal, .. } => {
                warn!(ordinal:%; "fuchsia.component/ExecutionController received unknown method");
            }
        }
    }
}

pub struct ExecutionControllerTask {
    _task: fasync::Task<()>,
    control_handle: fcomponent::ExecutionControllerControlHandle,
    stop_payload: Option<StopInfo>,
}

impl Drop for ExecutionControllerTask {
    fn drop(&mut self) {
        match self.stop_payload.as_ref() {
            Some(payload) => {
                // There's not much we can do if the other end has closed their channel
                let _ = self.control_handle.send_on_stop(&fcomponent::StoppedPayload {
                    status: Some(zx::Status::result_into_raw(payload.termination_status)),
                    exit_code: payload.exit_code,
                    ..Default::default()
                });
            }
            None => {
                // TODO(https://fxbug.dev/42081036): stop_payload is not when system is shutting down
                error!("stop_payload was not set before the ExecutionControllerTask was dropped");
            }
        }
    }
}

impl ExecutionControllerTask {
    pub fn set_stop_payload(&mut self, info: StopInfo) {
        self.stop_payload = Some(info);
    }
}

#[cfg(all(test, not(feature = "src_model_tests")))]
mod tests {
    use super::*;
    use crate::model::actions::{ActionKey, StartAction};
    use crate::model::testing::routing_test_helpers::RoutingTestBuilder;
    use crate::model::testing::test_helpers::component_decl_with_test_runner;
    use assert_matches::assert_matches;
    use cm_rust_testing::ComponentDeclBuilder;
    use fidl::endpoints::{create_proxy, create_proxy_and_stream};
    use fidl_fuchsia_process as fprocess;
    use fuchsia_runtime::{HandleInfo, HandleType};
    use futures::channel::oneshot;
    use moniker::Moniker;

    /// If something else (such as a capability being opened) starts a component while a
    /// `Controller.Start` call for it is in progress, the call should fail like it would have if
    /// the component was already started when the call was made, instead of succeeding without
    /// giving the component the call's arguments.
    #[fuchsia::test]
    async fn start_when_started_concurrently() {
        let components = vec![
            ("root", ComponentDeclBuilder::new().child_default("child").build()),
            ("child", component_decl_with_test_runner()),
        ];
        // Block resolving the child, so that the first start of the child stays in progress until
        // it's unblocked.
        let (resolving_tx, resolving_rx) = oneshot::channel();
        let (continue_tx, continue_rx) = oneshot::channel();
        let test = RoutingTestBuilder::new("root", components)
            .add_blocker("child", resolving_tx, continue_rx)
            .build()
            .await;
        let root = test.model.root().find_and_maybe_resolve(&Moniker::root()).await.unwrap();
        let child = root.find(&"child".try_into().unwrap()).await.unwrap();

        // Start the child like it's started when one of its capabilities is opened.
        let other_start = child
            .actions()
            .register_no_wait(StartAction::new(
                StartReason::AccessCapability {
                    target: Moniker::root(),
                    name: "fuchsia.examples.Echo".parse().unwrap(),
                },
                None,
                IncomingCapabilities::default(),
            ))
            .await;
        resolving_rx.await.unwrap();

        // Call `Controller.Start` while the other start is in progress.
        let (controller, controller_stream) =
            create_proxy_and_stream::<fcomponent::ControllerMarker>();
        let _controller_task =
            fasync::Task::spawn(serve_controller(child.as_weak(), controller_stream));
        let (execution_controller, execution_controller_server_end) =
            create_proxy::<fcomponent::ExecutionControllerMarker>();
        let (numbered_handle, numbered_handle_peer) = zx::EventPair::create();
        let start_fut = controller.start(
            fcomponent::StartChildArgs {
                numbered_handles: Some(vec![fprocess::HandleInfo {
                    handle: numbered_handle_peer.into(),
                    id: HandleInfo::new(HandleType::User0, 0).as_raw(),
                }]),
                ..Default::default()
            },
            execution_controller_server_end,
        );

        // Wait for the `Controller.Start` call to wait on the other start, which happens once its
        // start action is deduplicated with the other start action.
        loop {
            let notifier = child.actions().wait(ActionKey::Start).await.unwrap();
            // expected reference count:
            // - 1 for the ActionsManager that owns the notifier
            // - 1 for `other_start`
            // - 1 for `notifier`
            // - 1 for the `Controller.Start` call
            if notifier.get_reference_count().unwrap() == 4 {
                break;
            }
            fasync::Timer::new(fasync::MonotonicInstant::after(
                zx::MonotonicDuration::from_millis(100),
            ))
            .await;
        }

        // Let the other start finish.
        continue_tx.send(()).unwrap();
        other_start.await.unwrap();
        assert!(child.is_started().await);

        assert_eq!(start_fut.await.unwrap(), Err(fcomponent::Error::InstanceAlreadyStarted));
        // The execution controller isn't attached to the child's execution, so it's closed without
        // an `OnStop` event. The numbered handle wasn't given to the child, so it's closed too.
        assert_matches!(execution_controller.take_event_stream().next().await, None);
        fasync::OnSignals::new(&numbered_handle, zx::Signals::EVENTPAIR_PEER_CLOSED).await.unwrap();
    }
}
