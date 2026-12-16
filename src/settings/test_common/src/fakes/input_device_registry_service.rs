// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fakes::service::Service;
use crate::helpers::clone_media_buttons_event_without_wake_lease;
use anyhow::{Error, format_err};
use fidl::endpoints::ServerEnd;
use fidl::prelude::*;
use fidl_fuchsia_ui_input::MediaButtonsEvent;
use fidl_fuchsia_ui_policy::MediaButtonsListenerProxy;
use fuchsia_async as fasync;
use fuchsia_sync::RwLock;
use futures::TryStreamExt;
use std::cell::Cell;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionBehavior {
    Serve,
    Fail,
    CloseOnConnect,
    CloseWithEpitaph(zx::Status),
}

pub struct InputDeviceRegistryService {
    listeners: Rc<RwLock<Vec<MediaButtonsListenerProxy>>>,
    last_sent_event: Rc<RwLock<Option<MediaButtonsEvent>>>,
    connection_behavior: ConnectionBehavior,
    connect_count: usize,
    register_count: Rc<Cell<usize>>,
    send_event_before_register_ack: bool,
}

#[allow(clippy::new_without_default)]
impl InputDeviceRegistryService {
    pub fn new() -> Self {
        Self {
            listeners: Rc::new(RwLock::new(Vec::new())),
            last_sent_event: Rc::new(RwLock::new(None)),
            connection_behavior: ConnectionBehavior::Serve,
            connect_count: 0,
            register_count: Rc::new(Cell::new(0)),
            send_event_before_register_ack: false,
        }
    }

    pub fn set_connection_behavior(&mut self, behavior: ConnectionBehavior) {
        self.connection_behavior = behavior;
    }

    pub fn set_send_event_before_register_ack(&mut self, enabled: bool) {
        self.send_event_before_register_ack = enabled;
    }

    pub fn register_count(&self) -> usize {
        self.register_count.get()
    }

    pub fn connect_count(&self) -> usize {
        self.connect_count
    }

    pub fn listener_count(&self) -> usize {
        self.listeners.read().len()
    }

    pub fn all_listeners_closed(&self) -> bool {
        self.listeners.read().iter().all(|listener| listener.is_closed())
    }

    pub fn close_all_listeners(&self) {
        self.listeners.write().clear();
    }

    pub fn clear_last_event(&self) {
        *self.last_sent_event.write() = None;
    }

    pub async fn send_media_button_event(&self, event: MediaButtonsEvent) {
        *self.last_sent_event.write() = Some(clone_media_buttons_event_without_wake_lease(&event));
        let listeners = self.listeners.read().clone();
        for listener in listeners {
            let _ = listener.on_event(clone_media_buttons_event_without_wake_lease(&event)).await;
        }
    }
}

impl Service for InputDeviceRegistryService {
    fn can_handle_service(&self, service_name: &str) -> bool {
        service_name == fidl_fuchsia_ui_policy::DeviceListenerRegistryMarker::PROTOCOL_NAME
    }

    fn process_stream(&mut self, service_name: &str, channel: zx::Channel) -> Result<(), Error> {
        if !self.can_handle_service(service_name) {
            return Err(format_err!("can't handle service"));
        }

        self.connect_count += 1;

        let server_end =
            ServerEnd::<fidl_fuchsia_ui_policy::DeviceListenerRegistryMarker>::new(channel);
        let mut manager_stream = match self.connection_behavior {
            ConnectionBehavior::Serve => server_end.into_stream(),
            ConnectionBehavior::Fail => return Err(format_err!("exiting early")),
            ConnectionBehavior::CloseOnConnect => return Ok(()),
            ConnectionBehavior::CloseWithEpitaph(status) => {
                let _ = server_end.close_with_epitaph(status);
                return Ok(());
            }
        };

        let listeners_handle = self.listeners.clone();
        let last_event = self.last_sent_event.clone();
        let register_count = self.register_count.clone();
        let send_event_before_register_ack = self.send_event_before_register_ack;

        fasync::Task::local(async move {
            while let Ok(Some(req)) = manager_stream.try_next().await {
                if let fidl_fuchsia_ui_policy::DeviceListenerRegistryRequest::RegisterListener {
                    listener,
                    responder,
                } = req
                {
                    register_count.set(register_count.get() + 1);
                    let proxy = listener.into_proxy();
                    // Save the listener.
                    listeners_handle.write().push(proxy.clone());
                    let last_event_clone = last_event
                        .read()
                        .as_ref()
                        .map(clone_media_buttons_event_without_wake_lease);
                    if send_event_before_register_ack {
                        if let Some(event) = last_event_clone {
                            let _ = proxy.on_event(event).await;
                        }
                        let _ = responder.send();
                    } else {
                        // Acknowledge the registration.
                        let _ = responder.send();
                        // Send the last event if there was one.
                        if let Some(event) = last_event_clone {
                            let _ = proxy.on_event(event).await;
                        }
                    }
                }
            }
        })
        .detach();

        Ok(())
    }
}
