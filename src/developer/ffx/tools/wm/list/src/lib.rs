// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Result, format_err};
use fdomain_fuchsia_session_window::ManagerProxy;
use ffx_wm_list_args::WMListCommand;
use ffx_writer::SimpleWriter;
use fho::{FfxMain, FfxTool};
use safe_string::TermSafe;
use target_holders::moniker;

#[derive(FfxTool)]
pub struct ListTool {
    #[command]
    cmd: WMListCommand,
    #[with(moniker("core/session-manager"))]
    manager_proxy: ManagerProxy,
}

fho::embedded_plugin!(ListTool);

impl FfxMain for ListTool {
    type Writer = SimpleWriter;

    type Error = ::fho::Error;

    async fn main(self, mut writer: Self::Writer) -> fho::Result<()> {
        list_impl(self.manager_proxy, self.cmd, &mut writer).await?;
        Ok(())
    }
}

pub async fn list_impl<W: std::io::Write>(
    manager_proxy: ManagerProxy,
    _cmd: WMListCommand,
    writer: &mut W,
) -> Result<()> {
    writeln!(writer, "Windows in the current session:")?;
    match manager_proxy.list().await {
        Ok(views) => {
            for view in views {
                let pos = view.position;
                let id = TermSafe::from_str_escaped(&view.id);
                writeln!(writer, "{pos}: {id}")?;
            }
            Ok(())
        }
        Err(e) => Err(format_err!("{:?}", e)),
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fdomain_fuchsia_session_window::{ListedView, ManagerRequest};
    use ffx_writer::TestBuffers;
    use target_holders::fake_proxy;

    fn setup_fake_manager_proxy(listed_views: Vec<ListedView>) -> ManagerProxy {
        let client = fdomain_local::local_client_empty();
        fake_proxy(client, move |req| match req {
            ManagerRequest::Cycle { .. } => unreachable!(),
            ManagerRequest::Focus { .. } => unreachable!(),
            ManagerRequest::List { responder } => {
                let _ = responder.send(&listed_views);
            }
            ManagerRequest::SetOrder { .. } => unreachable!(),
            _ => unreachable!(),
        })
    }

    #[fuchsia::test]
    async fn test_list() {
        let listed_views = vec![
            ListedView { position: 0, id: "view0".to_string() },
            ListedView { position: 1, id: "view1".to_string() },
            ListedView { position: 2, id: "view2".to_string() },
            ListedView { position: 3, id: "view3".to_string() },
        ];
        let proxy = setup_fake_manager_proxy(listed_views);
        let list_cmd = WMListCommand {};
        let mut writer = Vec::new();
        let result = list_impl(proxy, list_cmd, &mut writer).await;
        assert!(result.is_ok());
        let output = String::from_utf8(writer).unwrap();
        assert_eq!(
            output,
            "Windows in the current session:\n0: view0\n1: view1\n2: view2\n3: view3\n"
        );
    }

    #[fuchsia::test]
    async fn test_list_preserves_printable_utf8() {
        let listed_views = vec![
            ListedView { position: 0, id: "My Window (1) - [status: ok]".to_string() },
            ListedView { position: 1, id: "My Window - 日本語 🚀".to_string() },
            ListedView { position: 2, id: "Café résumé".to_string() },
        ];
        let proxy = setup_fake_manager_proxy(listed_views);
        let mut writer = Vec::new();
        list_impl(proxy, WMListCommand {}, &mut writer).await.unwrap();
        let output = String::from_utf8(writer).unwrap();
        assert_eq!(
            output,
            "Windows in the current session:\n\
            0: My Window (1) - [status: ok]\n\
            1: My Window - 日本語 🚀\n\
            2: Café résumé\n"
        );
    }

    #[fuchsia::test]
    async fn test_list_escapes_ansi_csi_and_osc_sequences() {
        let listed_views = vec![
            ListedView { position: 0, id: "\x1b[2J\x1b[HCOMPROMISED".to_string() },
            ListedView { position: 1, id: "\x1b]52;c;cHduZWQ=\x07".to_string() },
            ListedView { position: 2, id: "\x1b]52;c;cHduZWQ=\x1b\\".to_string() },
        ];
        let proxy = setup_fake_manager_proxy(listed_views);
        let mut writer = Vec::new();
        list_impl(proxy, WMListCommand {}, &mut writer).await.unwrap();
        let output = String::from_utf8(writer).unwrap();
        assert!(!output.contains('\x1b'));
        assert!(!output.contains('\x07'));
        assert_eq!(
            output,
            "Windows in the current session:\n\
            0: \\u{1b}[2J\\u{1b}[HCOMPROMISED\n\
            1: \\u{1b}]52;c;cHduZWQ=\\u{7}\n\
            2: \\u{1b}]52;c;cHduZWQ=\\u{1b}\\\n"
        );
    }

    #[fuchsia::test]
    async fn test_list_escapes_newline_and_cr_forgery() {
        let listed_views = vec![
            ListedView { position: 0, id: "my_window\n100: fake_window".to_string() },
            ListedView { position: 1, id: "foo\rbar".to_string() },
            ListedView { position: 2, id: "a\r\nb\tc\x08d\x00e".to_string() },
        ];
        let proxy = setup_fake_manager_proxy(listed_views);
        let mut writer = Vec::new();
        list_impl(proxy, WMListCommand {}, &mut writer).await.unwrap();
        let output = String::from_utf8(writer).unwrap();
        assert_eq!(output.lines().count(), 4);
        assert!(!output.contains('\r'));
        assert!(!output.contains('\t'));
        assert!(!output.contains('\x08'));
        assert!(!output.contains('\0'));
        assert_eq!(
            output,
            "Windows in the current session:\n\
            0: my_window\\n100: fake_window\n\
            1: foo\\rbar\n\
            2: a\\r\\nb\\tc\\u{8}d\\u{0}e\n"
        );
    }

    #[fuchsia::test]
    async fn test_list_escapes_c1_and_del_controls() {
        let listed_views = vec![
            ListedView { position: 0, id: "\u{009b}2J".to_string() },
            ListedView { position: 1, id: "\u{009d}0;title\u{009c}".to_string() },
            ListedView { position: 2, id: "del\x7fc1\u{0080}\u{009f}".to_string() },
        ];
        let proxy = setup_fake_manager_proxy(listed_views);
        let mut writer = Vec::new();
        list_impl(proxy, WMListCommand {}, &mut writer).await.unwrap();
        let output = String::from_utf8(writer).unwrap();
        assert!(!output.contains('\u{009b}'));
        assert!(!output.contains('\u{009d}'));
        assert!(!output.contains('\u{009c}'));
        assert!(!output.contains('\x7f'));
        assert!(!output.contains('\u{0080}'));
        assert!(!output.contains('\u{009f}'));
        assert_eq!(
            output,
            "Windows in the current session:\n\
            0: \\u{9b}2J\n\
            1: \\u{9d}0;title\\u{9c}\n\
            2: del\\u{7f}c1\\u{80}\\u{9f}\n"
        );
    }

    #[fuchsia::test]
    async fn test_main_sanitizes_window_ids() {
        let listed_views =
            vec![ListedView { position: 0, id: "bad\x1b[31m_title\x1b[0m\n1: forged".to_string() }];
        let tool = ListTool {
            cmd: WMListCommand {},
            manager_proxy: setup_fake_manager_proxy(listed_views),
        };
        let buffers = TestBuffers::default();
        let writer = SimpleWriter::new_test(&buffers);
        tool.main(writer).await.unwrap();
        let output = buffers.into_stdout_str();
        assert!(!output.contains('\x1b'));
        assert_eq!(
            output,
            "Windows in the current session:\n\
            0: bad\\u{1b}[31m_title\\u{1b}[0m\\n1: forged\n"
        );
    }
}
