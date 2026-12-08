// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use crate::common::Lifecycle;
use crate::hw::mc146818;
use crate::migrate::*;
use crate::vmm::VmmHdl;

/// Bhyve VMM-emulated RTC (MC146818 or similar)
pub struct BhyveRtc {
    hdl: Arc<VmmHdl>,
}
impl BhyveRtc {
    pub fn create(hdl: Arc<VmmHdl>) -> Arc<Self> {
        Arc::new(Self { hdl })
    }

    /// Synchronizes the time within the virtual machine
    /// represented by `hdl` with the current system clock,
    /// accurate to the second.
    pub fn set_time(&self, time: Duration) -> io::Result<()> {
        self.hdl.rtc_settime(time)
    }

    /// Store memory size information within the NVRAM area of the RTC device.
    ///
    /// This provides a mechanism for transferring this sizing information
    /// to the host device software.
    /// - `low_mem_bytes`: Memory below 32-bit boundary, must be != 0
    /// - `high_mem_bytes`: Memory above 32-bit boundary
    ///
    /// Size(s) must be aligned to 4KiB.
    pub fn memsize_to_nvram(
        &self,
        low_mem_bytes: u32,
        high_mem_bytes: u64,
    ) -> io::Result<()> {
        for (offset, value) in
            mc146818::memsize_nvram(low_mem_bytes, high_mem_bytes)
        {
            self.hdl.rtc_write(offset, value)?;
        }

        Ok(())
    }
}

impl Lifecycle for BhyveRtc {
    fn type_name(&self) -> &'static str {
        "lpc-bhyve-rtc"
    }
    fn migrate(&self) -> Migrator<'_> {
        Migrator::Multi(self)
    }
}
impl MigrateMulti for BhyveRtc {
    fn export(
        &self,
        output: &mut PayloadOutputs,
        _ctx: &MigrateCtx,
    ) -> Result<(), MigrateStateError> {
        output.push(migrate::BhyveRtcV2::read(&self.hdl)?.into())
    }

    fn import(
        &self,
        offer: &mut PayloadOffers,
        _ctx: &MigrateCtx,
    ) -> Result<(), MigrateStateError> {
        offer.take::<migrate::BhyveRtcV2>()?.write(&self.hdl)?;
        Ok(())
    }
}

pub mod migrate {
    use crate::migrate::*;
    use crate::vmm;

    use serde::{Deserialize, Serialize};

    #[derive(Deserialize, Serialize)]
    pub struct BhyveRtcV2 {
        pub base_clock: i64,
        pub last_period: i64,
        #[serde(with = "serde_arrays")]
        pub cmos: [u8; 128],
        pub addr: u8,
    }
    impl From<bhyve_api::vdi_rtc_v2> for BhyveRtcV2 {
        fn from(value: bhyve_api::vdi_rtc_v2) -> Self {
            Self {
                base_clock: value.vr_base_clock,
                last_period: value.vr_last_period,
                cmos: value.vr_content,
                addr: value.vr_addr,
            }
        }
    }
    impl Into<bhyve_api::vdi_rtc_v2> for BhyveRtcV2 {
        fn into(self) -> bhyve_api::vdi_rtc_v2 {
            bhyve_api::vdi_rtc_v2 {
                vr_base_clock: self.base_clock,
                vr_last_period: self.last_period,
                vr_content: self.cmos,
                vr_addr: self.addr,
            }
        }
    }

    impl BhyveRtcV2 {
        pub(super) fn read(hdl: &vmm::VmmHdl) -> std::io::Result<Self> {
            let vdi = hdl
                .data_op(bhyve_api::VDC_RTC, 2)?
                .read::<bhyve_api::vdi_rtc_v2>()?;

            Ok(vdi.into())
        }

        pub(super) fn write(self, hdl: &vmm::VmmHdl) -> std::io::Result<()> {
            hdl.data_op(bhyve_api::VDC_RTC, 2)?
                .write::<bhyve_api::vdi_rtc_v2>(&self.into())?;

            Ok(())
        }
    }
    impl Schema<'_> for BhyveRtcV2 {
        fn id() -> SchemaId {
            ("bhyve-rtc", 2)
        }
    }
}
