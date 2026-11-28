// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::sync::Arc;

use thiserror::Error;

use crate::hw::pci::{topology::PciTopologyError, Bdf, Endpoint, LintrCfg};
use crate::intr_pins::{IntrPin, OrGateError};

pub mod i440fx;

#[derive(Debug, Error)]
pub enum ChipsetError {
    #[error(transparent)]
    PciTopologyError(#[from] PciTopologyError),

    #[error(transparent)]
    OrGateError(#[from] OrGateError),

    #[error("device is not hot-pluggable")]
    NotHotPluggable,

    #[error("device {0} is not hot-unpluggable")]
    NotHotUnpluggable(Bdf),
}

pub trait Chipset: Send + Sync {
    /// Attaches a PCI device to a PCI bus.
    ///
    /// It is called during machine initialization, but it can also be called
    /// while the machine is running (hotplug).
    ///
    /// Only certain devices (and potentially only certain PCI slots) can be
    /// hotplugged. Callers are expected to validate the feasibility of a
    /// hotplug by calling [Self::pci_bdf_is_hotpluggable] and
    /// [Endpoint::is_hotpluggable] prior to calling this function.
    fn pci_attach(
        &self,
        bdf: Bdf,
        dev: Arc<dyn Endpoint>,
        lintr_cfg: Option<LintrCfg>,
    ) -> Result<(), ChipsetError>;

    /// Detaches a PCI device from a PCI bus.
    ///
    /// It can be called while the machine is running (hot-unplug). It is
    /// expected that the device being hot-unplugged has been fully quiesced
    /// prior to calling this function since the device will have its
    /// [crate::hw::pci::bus::Attachment] dropped and lose access to guest
    /// memory.
    ///
    /// Only certain devices (and potentially only certain PCI slots) can be
    /// hot-unplugged. Callers are expected to validate the feasibility of a
    /// hot-unplug by calling [Self::pci_bdf_is_hotpluggable] and
    /// [Endpoint::is_hotpluggable] prior to calling this function.
    fn pci_detach(&self, bdf: Bdf) -> Result<(), ChipsetError>;

    /// Returns `true` if the given PCI location can be hotplugged or
    /// hot-unplugged. The result may depend on the device present at the
    /// location and/or the PCI bus slot configuration.
    fn pci_is_hotpluggable(&self, bdf: Bdf) -> Result<bool, ChipsetError>;

    fn power_pin(&self) -> Arc<dyn IntrPin>;
    fn reset_pin(&self) -> Arc<dyn IntrPin>;
}
