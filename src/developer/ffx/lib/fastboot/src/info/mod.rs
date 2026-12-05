// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::error::FfxFastbootError;
type Result<T> = std::result::Result<T, FfxFastbootError>;
use ffx_fastboot_interface::fastboot_interface::{FastbootInterface, Variable};
use safe_string::TermSafe;
use std::io::Write;
use tokio::sync::mpsc::{Receiver, Sender};

/// Aggregates fastboot variables from a callback listener.
pub async fn handle_variables_for_fastboot<W: Write>(
    writer: &mut W,
    mut var_server: Receiver<Variable>,
) -> Result<()> {
    loop {
        match var_server.recv().await {
            Some(Variable { name, value, .. }) => {
                writeln!(
                    writer,
                    "{}: {}",
                    TermSafe::from_str_escaped(&name),
                    TermSafe::from_str_escaped(&value),
                )?;
            }
            None => return Ok(()),
        }
    }
}

pub async fn info<F: FastbootInterface>(
    messenger: Sender<Variable>,
    fastboot_interface: &mut F,
) -> Result<()> {
    fastboot_interface.get_all_vars(messenger).await?;
    Ok(())
}

////////////////////////////////////////////////////////////////////////////////
// tests

#[cfg(test)]
mod test {
    use super::*;
    type Result<T> = std::result::Result<T, anyhow::Error>;
    use ffx_fastboot_interface::test::setup;
    use tokio::sync::mpsc;

    const INJECTED_VAR_NAME: &str = "var\x1b[31m\u{009B}";
    const INJECTED_VAR_VALUE: &str = "val\x1b[2J\x1b]0;title\x07\r\n";

    #[fuchsia::test]
    async fn test_showing_variables() -> Result<()> {
        let (_, mut proxy) = setup();
        let (client, mut server) = mpsc::channel(1);
        info(client, &mut proxy).await?;
        let e = server.recv().await.unwrap();
        assert_eq!(e, Variable { name: "test".to_string(), value: "test".to_string() });
        Ok(())
    }

    #[fuchsia::test]
    async fn test_handle_variables_for_fastboot_escapes_control_chars() {
        let (client, server) = mpsc::channel(4);
        client
            .send(Variable {
                name: INJECTED_VAR_NAME.to_string(),
                value: INJECTED_VAR_VALUE.to_string(),
            })
            .await
            .unwrap();
        client
            .send(Variable { name: "product".to_string(), value: "astro".to_string() })
            .await
            .unwrap();
        drop(client);

        let mut buf = Vec::new();
        handle_variables_for_fastboot(&mut buf, server).await.unwrap();
        let output = String::from_utf8(buf).unwrap();
        assert!(!output.contains('\x1b'));
        assert!(!output.contains('\x07'));
        assert!(!output.contains('\r'));
        assert!(!output.contains('\u{009B}'));
        assert_eq!(
            output,
            "var\\u{1b}[31m\\u{9b}: val\\u{1b}[2J\\u{1b}]0;title\\u{7}\\r\\n\nproduct: astro\n"
        );
    }
}
