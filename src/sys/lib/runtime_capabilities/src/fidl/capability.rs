// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{Capability, CapabilityBound, ConversionError, WeakInstanceToken};
use std::sync::Arc;
use vfs::directory::entry::DirectoryEntry;
use vfs::execution_scope::ExecutionScope;

impl Capability {
    pub fn try_into_directory_entry(
        self,
        scope: ExecutionScope,
        token: Arc<WeakInstanceToken>,
    ) -> Result<Arc<dyn DirectoryEntry>, ConversionError> {
        match self {
            Self::Connector(s) => s.try_into_directory_entry(scope, token),
            Self::DirConnector(s) => s.try_into_directory_entry(scope, token),
            Self::ConnectorRouter(s) => s.try_into_directory_entry(scope, token),
            Self::DictionaryRouter(s) => s.try_into_directory_entry(scope, token),
            Self::DirConnectorRouter(s) => s.try_into_directory_entry(scope, token),
            Self::DataRouter(s) => s.try_into_directory_entry(scope, token),
            Self::Dictionary(s) => s.try_into_directory_entry(scope, token),
            Self::Data(s) => Arc::new(s).try_into_directory_entry(scope, token),
            Self::Handle(s) => s.try_into_directory_entry(scope, token),
            Self::Instance(s) => s.try_into_directory_entry(scope, token),
        }
    }
}
