// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod hook_observer;
pub mod use_router;

use cm_rust::DictionaryValue;
use cm_types::Name;
use fidl_fuchsia_component as fcomponent;
use futures::channel::mpsc;
use futures::lock::Mutex;
use futures::stream::{self, Stream, StreamExt};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Returns a stream of the events in the receiver in `receiver_lock`. See the comment on
/// `crate::model::component::instance::ResolvedInstanceState` for more information on this
/// receiver.
///
/// The stream waits until it has locked the receiver before it returns any events, and keeps it
/// locked until the stream is dropped, so only one stream takes events from the receiver at a time.
/// Events are only taken from the receiver when the stream is polled, so any events that the stream
/// hasn't returned when it's dropped stay in the receiver for the next stream.
pub fn capability_requested_events(
    receiver_lock: Arc<Mutex<mpsc::UnboundedReceiver<fcomponent::Event>>>,
) -> impl Stream<Item = fcomponent::Event> {
    stream::once(receiver_lock.lock_owned())
        .flat_map(|mut receiver| stream::poll_fn(move |cx| receiver.poll_next_unpin(cx)))
}

/// Given a filter from an `UseEventStreamDecl`, extracts the set of strings listed under the key
/// "name". Returns None if the key doesn't exist.
pub fn names_from_filter(filter: &Option<BTreeMap<String, DictionaryValue>>) -> Option<Vec<Name>> {
    let names = match filter.as_ref()?.get(&"name".to_string()) {
        Some(DictionaryValue::Str(name)) => vec![Name::new(name).unwrap()],
        Some(DictionaryValue::StrVec(names)) => {
            names.iter().map(|n| Name::new(n).unwrap()).collect()
        }
        _ => return None,
    };
    Some(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use std::task::Poll;

    fn event(moniker: &str) -> fcomponent::Event {
        fcomponent::Event {
            header: Some(fcomponent::EventHeader {
                moniker: Some(moniker.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn moniker(event: Option<fcomponent::Event>) -> Option<String> {
        event?.header?.moniker
    }

    #[fuchsia::test]
    async fn capability_requested_events_one_stream_at_a_time() {
        let (sender, receiver) = mpsc::unbounded();
        let receiver = Arc::new(Mutex::new(receiver));
        let mut first = capability_requested_events(receiver.clone());
        let mut second = capability_requested_events(receiver.clone());
        sender.unbounded_send(event("a")).unwrap();
        sender.unbounded_send(event("b")).unwrap();

        // `first` locks the receiver when it takes an event, so `second` can't take any.
        assert_eq!(moniker(first.next().await).as_deref(), Some("a"));
        let mut second_next = second.next();
        assert_matches!(futures::poll!(&mut second_next), Poll::Pending);

        // Once `first` is dropped, `second` gets the events that `first` didn't take.
        drop(first);
        assert_eq!(moniker(second_next.await).as_deref(), Some("b"));
        sender.unbounded_send(event("c")).unwrap();
        assert_eq!(moniker(second.next().await).as_deref(), Some("c"));

        // The stream ends when the receiver's senders are gone.
        drop(sender);
        assert_matches!(second.next().await, None);
    }
}
