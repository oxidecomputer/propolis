// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::BTreeSet;

pub struct HotpluggableSlots(BTreeSet<u8>);
impl HotpluggableSlots {
    pub fn new<T: IntoIterator<Item = u8>>(iter: T) -> Self {
        Self(BTreeSet::from_iter(iter))
    }
    pub fn iter(&self) -> impl Iterator<Item = u8> + '_ {
        self.0.iter().copied()
    }
}
impl FromIterator<u8> for HotpluggableSlots {
    fn from_iter<I: IntoIterator<Item = u8>>(iter: I) -> Self {
        let mut slots = HotpluggableSlots(BTreeSet::new());
        for s in iter {
            slots.0.insert(s);
        }
        slots
    }
}
