// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::cpuset::CpusetControllerState;
use super::freezer::FreezerControllerState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ControllerType {
    Cpu,
    Cpuacct,
    Cpuset,
    Memory,
    Freezer,
    Blkio,
}

impl ControllerType {
    pub const ALL: [Self; 6] =
        [Self::Cpu, Self::Cpuacct, Self::Cpuset, Self::Memory, Self::Freezer, Self::Blkio];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Cpuacct => "cpuacct",
            Self::Cpuset => "cpuset",
            Self::Memory => "memory",
            Self::Freezer => "freezer",
            Self::Blkio => "blkio",
        }
    }

    /// Returns the controller name in the cgroup v2 hierarchy, or `None` if the controller is not
    /// exposed in `cgroup.controllers` / `cgroup.subtree_control` (`freezer` is a core v2
    /// interface and `cpuacct` is merged into `cpu`).
    pub fn v2_name(&self) -> Option<&'static str> {
        match self {
            Self::Cpu => Some("cpu"),
            Self::Cpuset => Some("cpuset"),
            Self::Memory => Some("memory"),
            Self::Blkio => Some("io"),
            Self::Cpuacct | Self::Freezer => None,
        }
    }

    /// Parses a cgroup v2 controller name from `cgroup.subtree_control`.
    pub fn from_v2_str(s: &str) -> Result<Self, ()> {
        match s {
            "cpu" => Ok(Self::Cpu),
            "cpuset" => Ok(Self::Cpuset),
            "memory" => Ok(Self::Memory),
            "io" => Ok(Self::Blkio),
            _ => Err(()),
        }
    }
}

impl std::str::FromStr for ControllerType {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "cpu" => Ok(Self::Cpu),
            "cpuacct" => Ok(Self::Cpuacct),
            "cpuset" => Ok(Self::Cpuset),
            "memory" => Ok(Self::Memory),
            "freezer" => Ok(Self::Freezer),
            "blkio" => Ok(Self::Blkio),
            _ => Err(()),
        }
    }
}

impl std::fmt::Display for ControllerType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControllerState {
    Cpuset(CpusetControllerState),
    Freezer(FreezerControllerState),
}
