// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, format_err};
use fidl_fuchsia_bluetooth_sys::{
    PairingDelegateRequest, PairingDelegateRequestStream, PairingMethod, Peer,
};
use fuchsia_bluetooth::types::{Address, PeerId};
use fuchsia_bluetooth::util::SanitizedStr;
use futures::StreamExt;
use futures::channel::mpsc::Sender;
use std::io::{self, Read, Write};

fn print_and_flush(msg: &str) {
    print!("{}", msg);
    io::stdout().flush().unwrap();
}

macro_rules! print_and_flush {
    ($fmt:expr) => {
        print_and_flush($fmt);
    };
    ($fmt:expr, $($arg:tt),*) => {
        print_and_flush(&format!($fmt, $($arg),*));
    };
}

fn handle_confirm(val: char) -> bool {
    if val == 'y' {
        println!("Accepted pairing");
        true
    } else {
        println!("Rejected pairing");
        false
    }
}

// Prompt the user for a single character input with the given |msg|. Blocks
// until the user enters one of the characters in |allowed|.
fn prompt_for_char(msg: &str, allowed: &[char]) -> Result<char, Error> {
    print_and_flush!("{}: ", msg);

    #[allow(clippy::unbuffered_bytes)]
    while let Some(input) = io::stdin().bytes().next() {
        match input {
            Ok(input) => {
                let input = input as char;
                if allowed.contains(&input) {
                    println!("{}", input);
                    return Ok(input);
                }
            }
            Err(e) => {
                println!("Failed to read input: {:?}", e);
                return Err(e.into());
            }
        };
    }
    unreachable!();
}

fn prompt_for_consent() -> bool {
    let val = prompt_for_char("Accept? (y/n)", &['y', 'n']).unwrap_or_else(|err| {
        eprintln!("Failed to read input: {:#?}", err);
        'n'
    });
    handle_confirm(val)
}

fn prompt_for_comparison(passkey: u32) -> bool {
    let msg = format!("Is the passkey '{}' displayed on device? (y/n)", passkey);
    let val = prompt_for_char(&msg, &['y', 'n']).unwrap_or_else(|err| {
        eprintln!("Failed to read input: {:#?}", err);
        'n'
    });
    handle_confirm(val)
}

fn prompt_for_remote_input(passkey: u32) -> bool {
    println!("Enter the passkey '{}' on the peer.", passkey);
    true
}

fn prompt_for_local_input() -> Option<u32> {
    print_and_flush!("Enter the passkey displayed on the peer (or nothing to reject): ");
    let mut passphrase = String::new();

    #[allow(clippy::unbuffered_bytes)]
    while let Some(input) = io::stdin().bytes().next() {
        match input {
            Ok(input) => {
                if input != 13 {
                    // Keep reading user's input until enter key is pressed.
                    print_and_flush!("{}", (input as char));
                    passphrase.push(input as char);
                    continue;
                }
                println!("");
                match passphrase.parse::<u32>() {
                    Ok(passkey) => return Some(passkey),
                    Err(_) => {
                        eprintln!("Error: passkey not an integer.");
                        return None;
                    }
                }
            }
            Err(e) => {
                println!("Failed to receive passkey: {:?}", e);
                return None;
            }
        }
    }
    unreachable!();
}

fn format_pairing_request_message(peer: &Peer) -> String {
    let address = match &peer.address {
        Some(address) => Address::from(address).to_string(),
        None => "Unknown Address".to_string(),
    };
    match &peer.name {
        Some(name) => format!("Pairing request from peer: {} ({})", SanitizedStr(name), address),
        None => format!("Pairing request from peer: {}", address),
    }
}

/// Handles requests from the `PairingDelegateRequestStream`, prompting for
/// user input when necessary. Signals the status of an `OnPairingComplete`
/// event using the provided  sig_channel.
pub async fn handle_requests(
    stream: PairingDelegateRequestStream,
    sig_channel: Sender<(PeerId, bool)>,
) -> Result<(), Error> {
    handle_requests_with_writer(stream, sig_channel, io::stdout()).await
}

async fn handle_requests_with_writer(
    mut stream: PairingDelegateRequestStream,
    mut sig_channel: Sender<(PeerId, bool)>,
    mut out: impl Write,
) -> Result<(), Error> {
    while let Some(req) = stream.next().await {
        match req {
            Ok(event) => match event {
                PairingDelegateRequest::OnPairingComplete { id, success, control_handle: _ } => {
                    writeln!(
                        out,
                        "Pairing complete for peer (id: {}, status: {})",
                        PeerId::from(id),
                        match success {
                            true => "success",
                            false => "failure",
                        }
                    )?;
                    sig_channel.try_send((id.into(), success))?;
                }
                PairingDelegateRequest::OnPairingRequest {
                    peer,
                    method,
                    displayed_passkey,
                    responder,
                } => {
                    writeln!(out, "{}", format_pairing_request_message(&peer))?;

                    let (accept, entered_passkey) = match method {
                        PairingMethod::Consent => (prompt_for_consent(), None),
                        PairingMethod::PasskeyComparison => {
                            (prompt_for_comparison(displayed_passkey), None)
                        }
                        PairingMethod::PasskeyDisplay => {
                            (prompt_for_remote_input(displayed_passkey), None)
                        }
                        PairingMethod::PasskeyEntry => match prompt_for_local_input() {
                            None => (false, None),
                            passkey => (true, passkey),
                        },
                    };
                    let _ = responder.send(
                        accept,
                        match entered_passkey {
                            Some(passkey) => passkey,
                            // Passkey value ignored if the method is not PasskeyEntry or PasskeyEntry failed.
                            None => 0u32,
                        },
                    );
                }
                PairingDelegateRequest::OnRemoteKeypress { id, keypress, control_handle: _ } => {
                    eprintln!("Peer: {} | {:?}", PeerId::from(id), keypress);
                }
            },
            Err(e) => return Err(format_err!("error encountered {:?}", e)),
        };
    }
    Err(format_err!("PairingDelegate channel closed (likely due to pre-existing PairingDelegate)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_bluetooth_sys::PairingDelegateMarker;
    use fuchsia_async as fasync;
    use futures::channel::mpsc::channel;

    #[fuchsia::test]
    async fn test_pairing_delegate() {
        let (pairing_delegate_client, pairing_delegate_server_stream) =
            fidl::endpoints::create_request_stream::<PairingDelegateMarker>();
        let (sig_sender, _sig_receiver) = channel(0);
        let pairing_server = handle_requests(pairing_delegate_server_stream, sig_sender);
        let delegate_server_task = fasync::Task::spawn(async move { pairing_server.await });

        std::mem::drop(pairing_delegate_client); // drop client to make channel close

        // Closing the client causes the server to exit.
        let _ = delegate_server_task.await.expect_err("should have returned error");
    }

    #[fuchsia::test]
    fn test_format_pairing_request_message_clean_and_missing_fields() {
        let empty_peer = Peer::default();
        assert_eq!(
            format_pairing_request_message(&empty_peer),
            "Pairing request from peer: Unknown Address"
        );

        let addr_only = Peer {
            address: Some(Address::Public([6, 5, 4, 3, 2, 1]).into()),
            ..Default::default()
        };
        assert_eq!(
            format_pairing_request_message(&addr_only),
            "Pairing request from peer: [address (public) 01:02:03:04:05:06]"
        );

        let empty_name = Peer {
            name: Some(String::new()),
            address: Some(Address::Public([6, 5, 4, 3, 2, 1]).into()),
            ..Default::default()
        };
        assert_eq!(
            format_pairing_request_message(&empty_name),
            "Pairing request from peer:  ([address (public) 01:02:03:04:05:06])"
        );

        let benign = Peer {
            name: Some("Jürgen's \"日本語\" Watch ⌚".to_string()),
            address: Some(Address::Random([6, 5, 4, 3, 2, 1]).into()),
            ..Default::default()
        };
        assert_eq!(
            format_pairing_request_message(&benign),
            "Pairing request from peer: Jürgen's \"日本語\" Watch ⌚ ([address (random) 01:02:03:04:05:06])"
        );
    }

    #[fuchsia::test]
    fn test_format_pairing_request_message_sanitizes_control_and_bidi_chars() {
        let spoofed = Peer {
            name: Some(
                "Trusted\r\x1b[2KFake\nIs the passkey '123456' displayed?\t\0\x07\x08\x1b]0;pwn\x07\x7f\u{0085}\u{009b}31m\u{009d}0;x\u{009c}\u{2028}\u{2029}\u{061c}\u{200e}\u{200f}\u{202e}\u{2066}\x1b"
                    .to_string(),
            ),
            address: Some(Address::Public([6, 5, 4, 3, 2, 1]).into()),
            ..Default::default()
        };
        assert_eq!(
            format_pairing_request_message(&spoofed),
            r"Pairing request from peer: Trusted\r\u{1b}[2KFake\nIs the passkey '123456' displayed?\t\u{0}\u{7}\u{8}\u{1b}]0;pwn\u{7}\u{7f}\u{85}\u{9b}31m\u{9d}0;x\u{9c}\u{2028}\u{2029}\u{61c}\u{200e}\u{200f}\u{202e}\u{2066}\u{1b} ([address (public) 01:02:03:04:05:06])"
        );

        let without_addr =
            Peer { name: Some("Bad\x1b[31m\u{009b}2J\u{202e}".to_string()), ..Default::default() };
        assert_eq!(
            format_pairing_request_message(&without_addr),
            r"Pairing request from peer: Bad\u{1b}[31m\u{9b}2J\u{202e} (Unknown Address)"
        );
    }

    #[fuchsia::test]
    async fn test_on_pairing_request_passkey_display_with_escape_name() {
        let (client, stream) = fidl::endpoints::create_proxy_and_stream::<PairingDelegateMarker>();
        let (sig_sender, _sig_receiver) = channel(1);
        let mut output = Vec::new();

        let peer = Peer {
            name: Some("Attacker\x1b[2J\u{009b}31m\nfake".to_string()),
            address: Some(Address::Public([6, 5, 4, 3, 2, 1]).into()),
            ..Default::default()
        };
        let ((accept, passkey), server_result) = futures::join!(
            async {
                let response = client
                    .on_pairing_request(&peer, PairingMethod::PasskeyDisplay, 654321)
                    .await
                    .expect("FIDL call succeeded");
                drop(client);
                response
            },
            handle_requests_with_writer(stream, sig_sender, &mut output),
        );
        assert!(accept);
        assert_eq!(passkey, 0);
        let _ = server_result.expect_err("closing client ends delegate");
        assert_eq!(
            String::from_utf8(output).expect("valid UTF-8"),
            "Pairing request from peer: Attacker\\u{1b}[2J\\u{9b}31m\\nfake ([address (public) 01:02:03:04:05:06])\n"
        );
    }
}
