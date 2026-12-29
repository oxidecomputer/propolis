// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::BTreeMap;
use std::fmt;

use table::{Table, Type127};

mod bits;
pub mod table;

/// SMBIOS version.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub enum SmbiosVersion {
    V2_7,
    V3_0,
}

/// Collection of SMBIOS [table] instances, which will be rendered out
/// into two blocks of raw bytes representing the SMBIOS Entry Point and
/// SMBIOS Structure Table.
pub struct Tables {
    tables: BTreeMap<Handle, Vec<u8>>,
    total_size: usize,
    max_single_size: usize,
    eot_handle: Handle,
    version: SmbiosVersion,
}
impl Tables {
    /// Create a new [Tables] collection.
    ///
    /// # Arguments
    /// - `eot_handle`: [Handle] for the automatically-added
    /// [end-of-table](table::Type127) structure, which must terminate the
    /// Structure Table.
    pub fn new(eot_handle: Handle) -> Self {
        let mut this = Self {
            tables: BTreeMap::new(),
            total_size: 0,
            max_single_size: 0,
            eot_handle,
            version: SmbiosVersion::V2_7,
        };
        this.add(eot_handle, &Type127::default()).unwrap();

        this
    }

    /// Add a [Table] to this collection
    ///
    /// # Arguments
    /// - `handle`: SMBIOS [Handle] to identify this table
    /// - `table`: [Table] to be added
    pub fn add(
        &mut self,
        handle: Handle,
        table: &dyn Table,
    ) -> Result<(), TableError> {
        let table_bytes = table.render(handle)?;
        let table_size = table_bytes.len();
        assert!(table_size != 0, "table should not be zero-length");

        if let Some(conflict) = self.tables.insert(handle, table_bytes) {
            // replace the item which we conflicted with in the first place
            let _ = self.tables.insert(handle, conflict);
            Err(TableError::HandleConflict(handle))
        } else {
            self.total_size += table_size;
            self.max_single_size = usize::max(self.max_single_size, table_size);
            // Use the highest version required by any of the tables.
            self.version = self.version.max(table.min_version());

            Ok(())
        }
    }

    /// Build Entry Point structure.  Emits the raw-byte values of both the
    /// Entry Point and the associated Structure Table data.
    pub fn commit(self) -> TableBytes {
        let ep_data = match self.version {
            SmbiosVersion::V2_7 => {
                let mut data = bits::EntryPoint32::new();
                data.table_length = self.total_size as u16;
                data.num_structs = self.tables.len() as u16;
                data.max_struct_sz = self.max_single_size as u16;
                data.update_cksums();
                data.to_raw_bytes().to_vec()
            }
            SmbiosVersion::V3_0 => {
                let mut data = bits::EntryPoint64::new();
                data.max_table_size = self.total_size as u32;
                data.update_cksums();
                data.to_raw_bytes().to_vec()
            }
        };

        let mut table_data = Vec::with_capacity(self.total_size);
        for (handle, table) in self.tables.iter() {
            // copy all non-EoT tables
            if *handle != self.eot_handle {
                table_data.extend_from_slice(table);
            }
        }
        // end-of-table goes at the end
        table_data.extend_from_slice(
            self.tables.get(&self.eot_handle).expect("EoT entry is present"),
        );

        TableBytes { entry_point: ep_data, structure_table: table_data }
    }
}

pub struct TableBytes {
    pub entry_point: Vec<u8>,
    pub structure_table: Vec<u8>,
}

/// Possible errors when rendering or adding [Table] entries to [Tables]
#[derive(thiserror::Error, Debug)]
pub enum TableError {
    #[error("Conflicting handle {0}")]
    HandleConflict(Handle),
    #[error("Invalid processor {field}: {value} is reserved")]
    InvalidProcessorCount { field: &'static str, value: u16 },
}

/// Structure Handle
///
/// A 16-bit number used to uniquely identify a single structure in a collection
/// of SMBIOS tables.
///
/// Defaults to 0xffff, which is considered "Unknown" in most SMBIOS tables.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Ord, PartialOrd)]
#[repr(transparent)]
pub struct Handle(pub u16);
impl Handle {
    pub const UNKNOWN: Self = Self(0xffff);
}
impl fmt::Display for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}
/// Default to the Unknown handle
impl Default for Handle {
    fn default() -> Self {
        Self::UNKNOWN
    }
}
impl From<u16> for Handle {
    fn from(value: u16) -> Self {
        Self(value)
    }
}
impl From<Handle> for u16 {
    fn from(value: Handle) -> Self {
        value.0
    }
}

/// SMBIOS-compatible string
///
/// Strings associated with an SMBIOS table are NUL-terminated, and concatenated
/// together directly following the formatted area of the table.  The
/// [tables](table) string data accept this type in order to expedite proper
/// formatting when they are rendered to raw bytes.
#[derive(Default, Clone)]
pub struct SmbString(Vec<u8>);
impl SmbString {
    pub const fn empty() -> Self {
        Self(Vec::new())
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
}
impl AsRef<[u8]> for SmbString {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
impl TryFrom<Vec<u8>> for SmbString {
    type Error = SmbStringNulError;

    fn try_from(value: Vec<u8>) -> Result<Self, Self::Error> {
        if value.contains(&0) {
            Err(SmbStringNulError())
        } else {
            Ok(Self(value))
        }
    }
}
impl TryFrom<&str> for SmbString {
    type Error = SmbStringNulError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Self::try_from(value.to_owned().into_bytes())
    }
}
impl TryFrom<String> for SmbString {
    type Error = SmbStringNulError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::try_from(value.into_bytes())
    }
}

/// Error emitted when attempting to convert data bearing a NUL into a
/// [SmbString]
#[derive(thiserror::Error, Debug)]
#[error("String contains NUL byte")]
pub struct SmbStringNulError();

#[cfg(test)]
mod test {
    use super::*;
    use std::mem::offset_of;

    #[test]
    fn smbios_v2_7() {
        let type4 = table::Type4 { core_count: 4, ..table::Type4::default() };
        let mut tables = Tables::new(0x7f00.into());
        tables.add(0x0300.into(), &type4).unwrap();

        let bytes = tables.commit();
        assert_eq!(sum_bytes(&bytes.entry_point), 0);
        assert_eq!(bytes.entry_point[0..4], *b"_SM_");
        assert_eq!(
            read_u16(
                &bytes.structure_table,
                offset_of!(bits::Type4V2_7, core_count)
            ),
            4,
        );
    }

    #[test]
    fn smbios_v3_0() {
        let type4 = table::Type4 { core_count: 300, ..table::Type4::default() };
        let mut tables = Tables::new(0x7f00.into());
        tables.add(0x0300.into(), &type4).unwrap();

        let bytes = tables.commit();
        assert_eq!(sum_bytes(&bytes.entry_point), 0);
        assert_eq!(bytes.entry_point[0..5], *b"_SM3_");
        assert_eq!(
            read_u16(
                &bytes.structure_table,
                offset_of!(bits::Type4V3_0, core_count)
            ),
            0xff,
        );
        assert_eq!(
            read_u16(
                &bytes.structure_table,
                offset_of!(bits::Type4V3_0, core_count2)
            ),
            300,
        );
    }

    #[test]
    fn add_rejects_reserved_processor_counts() {
        use table::Type4;

        let mut tables = Tables::new(0x7f00.into());
        for (expected, processor) in [
            ("core_count", Type4 { core_count: 0xffff, ..Type4::default() }),
            (
                "core_enabled",
                Type4 { core_enabled: 0xffff, ..Type4::default() },
            ),
            (
                "thread_count",
                Type4 { thread_count: 0xffff, ..Type4::default() },
            ),
        ] {
            let err = tables.add(0x0300.into(), &processor).unwrap_err();
            assert!(matches!(
                err,
                TableError::InvalidProcessorCount { field, value: 0xffff }
                    if field == expected
            ));
        }
        tables.add(0x0300.into(), &Type4::default()).unwrap();
    }

    fn sum_bytes(data: &[u8]) -> u8 {
        data.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte))
    }

    pub fn read_u16(data: &[u8], offset: usize) -> u16 {
        u16::from_le_bytes(
            <[u8; 2]>::try_from(&data[offset..offset + 2]).unwrap(),
        )
    }
}
