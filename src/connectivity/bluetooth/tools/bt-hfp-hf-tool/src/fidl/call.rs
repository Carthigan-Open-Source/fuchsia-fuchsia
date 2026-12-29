// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Result, format_err};
use async_utils::hanging_get::client::HangingGetStream;
use fidl_fuchsia_bluetooth_hfp as hfp;
use fuchsia_async as fasync;
use fuchsia_async::Task;
use fuchsia_sync::Mutex;
use futures::StreamExt;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

pub type LocalCallId = u64;

#[derive(Clone)]
pub struct Call {
    pub local_id: LocalCallId,

    number: String,
    direction: hfp::CallDirection,
    state: hfp::CallState,

    #[allow(unused)]
    pub proxy: hfp::CallProxy,
}

struct CallProxyTask {
    local_id: LocalCallId,

    calls: Arc<Mutex<HashMap<LocalCallId, Call>>>,
    proxy: hfp::CallProxy,
}

impl fmt::Debug for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "call {}: [ number: {:?}, direction: {:?}, state: {:?} ]",
            self.local_id, self.number, self.direction, self.state,
        )
    }
}

impl Call {
    pub fn new_call_with_task(
        local_id: LocalCallId,
        number: String,
        direction: hfp::CallDirection,
        state: hfp::CallState,
        calls: Arc<Mutex<HashMap<LocalCallId, Call>>>,
        proxy: hfp::CallProxy,
    ) -> (Call, Task<LocalCallId>) {
        let call_task = CallProxyTask { local_id, calls, proxy: proxy.clone() };
        let call_fut = call_task.run();
        let task = fasync::Task::local(call_fut);

        let call = Call { local_id, number, direction, state, proxy };
        (call, task)
    }
}

impl CallProxyTask {
    async fn run(mut self) -> LocalCallId {
        let result = self.run_inner().await;
        if let Err(err) = result {
            println!("Error running Peer task for call {}: {err:?}", self.local_id)
        }

        self.local_id
    }

    async fn run_inner(&mut self) -> Result<()> {
        let mut call_state_stream =
            HangingGetStream::new(self.proxy.clone(), hfp::CallProxy::watch_state);
        loop {
            let new_call_state = call_state_stream.next().await;
            let new_call_state = match new_call_state {
                Some(Ok(state)) => state,
                Some(Err(fidl::Error::ClientChannelClosed { .. })) | None => return Ok(()),
                Some(Err(err)) => Err(format_err!("FIDL error: {err}"))?,
            };

            self.handle_new_call_state(new_call_state);
            if new_call_state == hfp::CallState::Terminated {
                return Ok(());
            }
        }
    }

    fn handle_new_call_state(&mut self, new_state: hfp::CallState) {
        let mut calls = self.calls.lock();
        let call = calls.get_mut(&self.local_id);

        match call {
            None => {
                println!("BUG: got state {new_state:?} for nonexistent call {}", self.local_id)
            }
            Some(call) => {
                println!(
                    "Got state update for call {}: {:?} -> {:?})",
                    call.local_id, call.state, new_state
                );
                call.state = new_state;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_LOCAL_CALL_ID: LocalCallId = 1;

    fn call_with_number(number: &str) -> (Call, hfp::CallRequestStream) {
        let (proxy, stream) = fidl::endpoints::create_proxy_and_stream::<hfp::CallMarker>();
        let call = Call {
            local_id: TEST_LOCAL_CALL_ID,
            number: number.to_string(),
            direction: hfp::CallDirection::MobileTerminated,
            state: hfp::CallState::IncomingRinging,
            proxy,
        };
        (call, stream)
    }

    #[fuchsia::test]
    fn debug_formats_valid_and_empty_numbers() {
        let _executor = fasync::TestExecutor::new();

        let (call, _stream) = call_with_number("+15551234567");
        assert_eq!(
            format!("{call:?}"),
            "call 1: [ number: \"+15551234567\", direction: MobileTerminated, state: IncomingRinging ]",
        );

        let (empty_call, _empty_stream) = call_with_number("");
        assert_eq!(
            format!("{empty_call:?}"),
            "call 1: [ number: \"\", direction: MobileTerminated, state: IncomingRinging ]",
        );
    }

    #[fuchsia::test]
    fn debug_escapes_control_and_formatting_characters() {
        let _executor = fasync::TestExecutor::new();
        let cases = [
            ("+1\x1b[2J555", r#"+1\u{1b}[2J555"#),
            ("+1\0\x07\x08\t\r\n\x7f555", r#"+1\0\u{7}\u{8}\t\r\n\u{7f}555"#),
            (
                "+1\u{0080}\u{0090}\u{009b}31m\u{009c}\u{009d}0;title\u{009f}555",
                r#"+1\u{80}\u{90}\u{9b}31m\u{9c}\u{9d}0;title\u{9f}555"#,
            ),
            (
                "+1\u{202e}555\u{2066}666\u{2069}\u{200f}\u{2028}\u{2029}",
                r#"+1\u{202e}555\u{2066}666\u{2069}\u{200f}\u{2028}\u{2029}"#,
            ),
            ("\"123\"\\456", r#"\"123\"\\456"#),
        ];

        for (raw_number, escaped_number) in cases {
            let (call, _stream) = call_with_number(raw_number);
            let formatted = format!("{call:?}");
            assert!(
                !formatted.chars().any(char::is_control),
                "formatted output still contains control character: {formatted:?}",
            );
            assert_eq!(
                formatted,
                format!(
                    "call 1: [ number: \"{escaped_number}\", direction: MobileTerminated, state: IncomingRinging ]",
                ),
            );
        }
    }
}
