// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub const MAIN_MENU: &[MenuItem] = &[
    MenuItem::Reboot,
    MenuItem::RebootBootloader,
    MenuItem::EnterFastboot,
    MenuItem::Sideload,
    MenuItem::WipeData,
    MenuItem::ViewLogs,
    MenuItem::PowerOff,
];

pub const FASTBOOT_MENU: &[MenuItem] =
    &[MenuItem::Reboot, MenuItem::EnterRecovery, MenuItem::RebootBootloader, MenuItem::PowerOff];

pub const WIPE_DATA_MENU: &[MenuItem] = &[MenuItem::WipeDataCancel, MenuItem::WipeDataConfirm];

pub const PROMPT_WIPE_DATA_MENU: &[MenuItem] = &[MenuItem::TryAgain, MenuItem::PromptWipeData];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuItem {
    Reboot,
    TryAgain,
    RebootBootloader,
    EnterFastboot,
    EnterRecovery,
    Sideload,
    WipeData,
    PromptWipeData,
    ViewLogs,
    PowerOff,
    WipeDataConfirm,
    WipeDataCancel,
}

impl MenuItem {
    pub fn title(&self) -> &str {
        match self {
            MenuItem::Reboot => "Reboot system now",
            MenuItem::TryAgain => "Try again",
            MenuItem::RebootBootloader => "Reboot to bootloader",
            MenuItem::EnterFastboot => "Enter fastboot",
            MenuItem::EnterRecovery => "Enter recovery",
            MenuItem::Sideload => "Apply update from ADB",
            MenuItem::WipeData => "Wipe data/factory reset",
            MenuItem::PromptWipeData => "Factory data reset",
            MenuItem::ViewLogs => "View recovery logs",
            MenuItem::PowerOff => "Power off",
            MenuItem::WipeDataConfirm => "Factory data reset",
            MenuItem::WipeDataCancel => "Cancel",
        }
    }
}

#[derive(Clone)]
pub struct Menu {
    items: &'static [MenuItem],
    current_index: usize,
    is_active: bool,
    message: Option<String>,
}

impl Menu {
    pub fn new(items: &'static [MenuItem]) -> Menu {
        Menu { items, current_index: 0, is_active: false, message: None }
    }

    pub fn with_message(items: &'static [MenuItem], message: impl Into<String>) -> Menu {
        Menu { items, current_index: 0, is_active: false, message: Some(message.into()) }
    }

    pub fn items(&self) -> &[MenuItem] {
        &self.items
    }

    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    pub fn set_message(&mut self, message: Option<String>) {
        self.message = message;
    }

    pub fn current_item(&self) -> &MenuItem {
        &self.items[self.current_index]
    }

    pub fn is_active(&self) -> bool {
        self.is_active
    }

    pub fn set_active(&mut self, is_active: bool) {
        self.is_active = is_active;
    }

    pub fn move_up(&mut self) {
        self.is_active = false;
        if self.current_index > 0 {
            self.current_index -= 1;
        } else {
            self.current_index = self.items.len() - 1;
        }
    }

    pub fn move_down(&mut self) {
        self.is_active = false;
        self.current_index = (self.current_index + 1) % self.items.len();
    }
}
