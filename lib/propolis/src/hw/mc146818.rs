// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! MC146818 real-time clock and CMOS RAM, emulated in userspace.
//!
//! This device is for hypervisors that do not emulate the RTC themselves.
//! The registers follow the Motorola MC146818A data sheet. The century byte
//! is at index 0x32, which is where the ACPI FADT of a PC conventionally
//! says it is.
//!
//! # Time of day
//!
//! The device has no counters. It stores the difference between the guest's
//! time and the host's wall clock, and it computes the time registers from
//! the host's clock and that difference on each read. If the host's clock is
//! stepped, the guest's RTC steps by the same amount.
//!
//! [`Mc146818::set_time`] sets the difference. A guest write to a time
//! register also sets it.
//!
//! A guest sets the clock in three steps: it sets the SET bit of register B,
//! writes the time registers one at a time, and clears the SET bit. While
//! SET is on, the device holds the time still, as the chip does. Otherwise
//! the time could roll over to the next second between two of the guest's
//! writes. When the guest clears SET, the clock starts from the time that
//! the guest wrote.
//!
//! Between two of those writes, the registers may hold a date that does not
//! exist. A guest that changes January 31 to February 1 and writes the month
//! first has February 31 until it writes the day. The device therefore
//! checks the date only when the guest clears SET. If the registers do not
//! hold a valid time at that point, the device discards what the guest
//! wrote, and the clock continues as if SET had not been on.
//!
//! After the time is set, the device counts the first second half a second
//! later, as the chip does. The documentation of `State::set_secs` explains why
//! this matters.
//!
//! # Reading a consistent time
//!
//! A guest reads the time one register at a time, and the second can change
//! between two reads. On the chip, a guest avoids this by reading register A
//! first. If the update-in-progress bit is clear, the time registers will
//! not change for at least 244 microseconds.
//!
//! The device never sets that bit. Instead, a read of register A records the
//! time, and reads of the time registers return the recorded time for the
//! next 50 milliseconds. A guest that reads register A and then the time
//! registers sees one instant. A guest that reads the time registers without
//! reading register A sees the time of each read.
//!
//! The periodic, alarm, and update-ended interrupts are not implemented.
//! Register C always reads as zero.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::common::*;
use crate::hw::ibmpc;
use crate::migrate::Migrator;
use crate::pio::{PioBus, PioFn};

const REG_SEC: u8 = 0x00;
const REG_MIN: u8 = 0x02;
const REG_HOUR: u8 = 0x04;
const REG_WDAY: u8 = 0x06;
const REG_MDAY: u8 = 0x07;
const REG_MONTH: u8 = 0x08;
const REG_YEAR: u8 = 0x09;
const REG_A: u8 = 0x0a;
const REG_B: u8 = 0x0b;
const REG_C: u8 = 0x0c;
const REG_D: u8 = 0x0d;
const REG_CENTURY: u8 = 0x32;

/// The reset value of register A. It selects the 32.768 kHz time base and a
/// periodic interrupt rate. The device does not use either field.
const REG_A_RESET: u8 = 0x26;
/// Register A: update in progress. The device never sets this bit. A read of
/// register A records the time for the reads that follow it instead. See the
/// module documentation.
const REG_A_UIP: u8 = 0x80;

/// Register B: the hours register is in 24-hour mode. When this bit is clear,
/// the hours register counts 1 to 12 and has a PM flag.
const REG_B_24H: u8 = 0x02;
/// Register B: the time registers are binary. When this bit is clear, they are
/// BCD.
const REG_B_BINARY: u8 = 0x04;
/// Register B: the bits that a reset clears. They are the periodic, alarm, and
/// update-ended interrupt enables and the square wave enable.
const REG_B_RESET_CLEARS: u8 = 0x78;
/// Register B: SET. While this bit is on, the time registers do not advance.
const REG_B_SET: u8 = 0x80;

/// Register D: the RAM and the time are valid.
const REG_D_VRT: u8 = 0x80;

/// The PM flag of the hours register in 12-hour mode.
const HOUR_PM: u8 = 0x80;

const NS_PER_SEC: i128 = 1_000_000_000;

/// The interval between a write that sets the chip's time and the first second
/// that the chip counts after it.
const SET_TO_NEXT_SECOND: Duration = Duration::from_millis(500);

/// How long the time registers show the time that a read of register A
/// recorded.
///
/// The chip promises 244 microseconds. A guest takes longer than that to read
/// seven registers when each read is an exit to this process, and longer again
/// under nested virtualization. The limit exists for a guest that reads
/// register A once and reads the time much later: it bounds how old the time
/// that such a guest reads can be.
const LATCH_LIFETIME: Duration = Duration::from_millis(50);

/// A date and time divided into the fields that the registers hold, except that
/// `year` is the full year and not two registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Time {
    year: u64,
    month: u64,
    day: u64,
    hour: u64,
    min: u64,
    sec: u64,
}

impl Time {
    fn from_secs(secs: u64) -> Self {
        let rem = secs % 86400;
        let (year, month, day) = civil_from_days((secs / 86400) as i64);
        Self {
            year,
            month,
            day,
            hour: rem / 3600,
            min: (rem / 60) % 60,
            sec: rem % 60,
        }
    }

    /// Returns the time as seconds since the Unix epoch. Returns `None` if the
    /// fields are not a valid date and time, or if the time is before the
    /// epoch.
    fn to_secs(self) -> Option<u64> {
        let Self { year, month, day, hour, min, sec } = self;
        if hour > 23 || min > 59 || sec > 59 {
            return None;
        }
        let days = days_from_civil(year, month, day);
        // days_from_civil accepts a day past the end of its month and returns a
        // day in the next month. Converting back detects that: for example, the
        // 31st of a 30-day month comes back as the 1st.
        if days < 0 || civil_from_days(days) != (year, month, day) {
            return None;
        }
        Some(days as u64 * 86400 + hour * 3600 + min * 60 + sec)
    }

    /// Returns the day of the week as the register counts it, with Sunday as 1.
    fn weekday(self) -> u64 {
        let days = days_from_civil(self.year, self.month, self.day);
        // Day 0 of the Unix epoch was a Thursday, which is 5.
        (days + 4).rem_euclid(7) as u64 + 1
    }
}

/// The time that a read of register A recorded.
struct Latch {
    time: Time,
    at: Instant,
}

struct State {
    index: u8,
    ram: [u8; 128],
    /// Guest wall-clock time minus host wall-clock time, in nanoseconds.
    offset_ns: i128,
    /// `Some` while the SET bit of register B is on. The value is the time that
    /// the registers show. It does not advance. The guest writes its fields
    /// one at a time, and between two writes it may be a date that does not
    /// exist.
    held: Option<Time>,
    latch: Option<Latch>,
}

impl State {
    fn new() -> Self {
        let mut ram = [0u8; 128];
        ram[usize::from(REG_A)] = REG_A_RESET;
        ram[usize::from(REG_B)] = REG_B_24H;
        ram[usize::from(REG_D)] = REG_D_VRT;
        Self { index: 0, ram, offset_ns: 0, held: None, latch: None }
    }

    fn host_now_ns() -> i128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos() as i128
    }

    fn reg_b(&self) -> u8 {
        self.ram[usize::from(REG_B)]
    }

    /// Returns the time of the guest's clock, in seconds since the Unix epoch.
    /// This is not what the registers show while SET is on.
    fn clock_secs(&self) -> u64 {
        ((Self::host_now_ns() + self.offset_ns) / NS_PER_SEC).max(0) as u64
    }

    /// Returns the time that the registers show.
    fn now(&self) -> Time {
        if let Some(held) = self.held {
            return held;
        }
        match &self.latch {
            Some(latch) if latch.at.elapsed() < LATCH_LIFETIME => latch.time,
            _ => Time::from_secs(self.clock_secs()),
        }
    }

    /// Sets the time to a whole second, on behalf of a guest write.
    ///
    /// The next second begins [`SET_TO_NEXT_SECOND`] after this call, which
    /// is what the chip does. The half second matters to a guest
    /// that keeps the RTC in step with its own clock. Such a guest writes the
    /// RTC on a second boundary of its own clock and later reads it on second
    /// boundaries. If the device also changed its seconds on those boundaries,
    /// each read would race with the change, and the guest would see the RTC
    /// differ from its own clock by a second on some reads and not on others.
    fn set_secs(&mut self, secs: u64) {
        self.set_time(Duration::from_secs(secs) + SET_TO_NEXT_SECOND);
    }

    fn set_time(&mut self, time: Duration) {
        self.offset_ns = time.as_nanos() as i128 - Self::host_now_ns();
        self.latch = None;
        if self.held.is_some() {
            self.held = Some(Time::from_secs(time.as_secs()));
        }
    }

    /// Encodes a value for a time register: binary or BCD, as register B
    /// selects.
    fn encode(&self, val: u64) -> u8 {
        if self.reg_b() & REG_B_BINARY != 0 {
            val as u8
        } else {
            (((val / 10) << 4) | (val % 10)) as u8
        }
    }

    /// Decodes the value of a time register. Returns `None` in BCD mode if
    /// either digit is greater than 9.
    fn decode(&self, val: u8) -> Option<u64> {
        if self.reg_b() & REG_B_BINARY != 0 {
            return Some(u64::from(val));
        }
        let (tens, ones) = (val >> 4, val & 0xf);
        (tens < 10 && ones < 10).then(|| u64::from(tens * 10 + ones))
    }

    fn encode_hour(&self, hour: u64) -> u8 {
        if self.reg_b() & REG_B_24H != 0 {
            return self.encode(hour);
        }
        // In 12-hour mode, hour 0 and hour 12 are both written as 12.
        let hour12 = match hour % 12 {
            0 => 12,
            h => h,
        };
        let pm = if hour >= 12 { HOUR_PM } else { 0 };
        self.encode(hour12) | pm
    }

    fn decode_hour(&self, val: u8) -> Option<u64> {
        if self.reg_b() & REG_B_24H != 0 {
            return self.decode(val);
        }
        let hour12 = self.decode(val & !HOUR_PM)?;
        if !(1..=12).contains(&hour12) {
            return None;
        }
        let pm = if val & HOUR_PM != 0 { 12 } else { 0 };
        Some(hour12 % 12 + pm)
    }

    fn read(&mut self, reg: u8) -> u8 {
        let reg = reg & 0x7f;
        if reg == REG_A {
            let time = Time::from_secs(self.clock_secs());
            self.latch = Some(Latch { time, at: Instant::now() });
        }
        let time = self.now();
        match reg {
            REG_SEC => self.encode(time.sec),
            REG_MIN => self.encode(time.min),
            REG_HOUR => self.encode_hour(time.hour),
            REG_WDAY => self.encode(time.weekday()),
            REG_MDAY => self.encode(time.day),
            REG_MONTH => self.encode(time.month),
            REG_YEAR => self.encode(time.year % 100),
            REG_C => 0,
            REG_CENTURY => self.encode(time.year / 100),
            other => self.ram[usize::from(other)],
        }
    }

    /// Handles a write to one register. A write to a time register sets that
    /// field of the time. A write to any index above the registers stores a
    /// byte of CMOS RAM.
    fn write(&mut self, reg: u8, val: u8) {
        let reg = reg & 0x7f;
        // A recorded time must not outlive a change to the time or to the
        // format of the registers.
        self.latch = None;
        match reg {
            REG_SEC | REG_MIN | REG_HOUR | REG_MDAY | REG_MONTH | REG_YEAR
            | REG_CENTURY => self.write_time(reg, val),
            // These writes are ignored. The device computes the day of the week
            // from the date, and registers C and D are read-only.
            REG_WDAY | REG_C | REG_D => {}
            REG_A => self.ram[usize::from(REG_A)] = val & !REG_A_UIP,
            REG_B => {
                let set = val & REG_B_SET != 0;
                if set && self.held.is_none() {
                    self.held = Some(self.now());
                } else if !set {
                    // If the held time is not a valid time, the clock is left
                    // as it was.
                    if let Some(secs) = self.held.take().and_then(Time::to_secs)
                    {
                        self.set_secs(secs);
                    }
                }
                self.ram[usize::from(REG_B)] = val;
            }
            other => self.ram[usize::from(other)] = val,
        }
    }

    /// Sets one field of the time from a write to its register.
    ///
    /// A value that cannot be decoded is ignored. While SET is on, any other
    /// value is stored, and the time is checked when the guest clears SET.
    ///
    /// While SET is off, the write takes effect at once, and it is ignored if
    /// the resulting time is not valid. The chip behaves differently: it
    /// stores any value and counts from it. This device has no counter that
    /// could hold an invalid value.
    fn write_time(&mut self, reg: u8, val: u8) {
        let mut time = self.now();
        let part = match reg {
            REG_HOUR => self.decode_hour(val),
            _ => self.decode(val),
        };
        let Some(part) = part else {
            return;
        };
        match reg {
            REG_SEC => time.sec = part,
            REG_MIN => time.min = part,
            REG_HOUR => time.hour = part,
            REG_MDAY => time.day = part,
            REG_MONTH => time.month = part,
            REG_YEAR => time.year = time.year / 100 * 100 + part,
            REG_CENTURY => time.year = part * 100 + time.year % 100,
            _ => unreachable!("register {reg:#x} holds no part of the time"),
        }
        if self.held.is_some() {
            self.held = Some(time);
        } else if let Some(secs) = time.to_secs() {
            self.set_secs(secs);
        }
    }
}

pub struct Mc146818 {
    state: Mutex<State>,
}

impl Mc146818 {
    pub fn create() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(State::new()) })
    }

    pub fn attach(self: &Arc<Self>, pio: &PioBus) {
        let this = Arc::clone(self);
        let piofn = Arc::new(move |port: u16, rwo: RWOp| this.pio_rw(port, rwo))
            as Arc<PioFn>;
        pio.register(ibmpc::PORT_RTC_INDEX, ibmpc::LEN_RTC, piofn).unwrap();
    }

    fn pio_rw(&self, start: u16, rwo: RWOp) {
        let mut state = self.state.lock().unwrap();
        match rwo {
            RWOp::Read(ro) => {
                let val = match start + ro.offset() as u16 {
                    ibmpc::PORT_RTC_DATA => {
                        let index = state.index;
                        state.read(index)
                    }
                    // The index register is write-only, and a read of its port
                    // returns 0xff.
                    _ => 0xff,
                };
                ro.write_u8(val);
            }
            RWOp::Write(wo) => {
                let port = start + wo.offset() as u16;
                let val = wo.read_u8();
                match port {
                    ibmpc::PORT_RTC_DATA => {
                        let index = state.index;
                        state.write(index, val);
                    }
                    _ => state.index = val,
                }
            }
        }
    }

    /// Sets the time of day that the guest reads. `time` is the time since the
    /// Unix epoch.
    pub fn set_time(&self, time: Duration) {
        self.state.lock().unwrap().set_time(time);
    }

    /// Writes one register or one byte of CMOS RAM, as a guest write to that
    /// index would.
    pub fn write_nvram(&self, offset: u8, val: u8) {
        self.state.lock().unwrap().write(offset, val);
    }
}

impl Lifecycle for Mc146818 {
    fn type_name(&self) -> &'static str {
        "lpc-mc146818"
    }
    /// On the chip, the time of day and the CMOS RAM are battery backed and are
    /// not changed by a reset. The same holds here. A reset clears the index
    /// register and the bits of register B in `REG_B_RESET_CLEARS`.
    fn reset(&self) {
        let mut state = self.state.lock().unwrap();
        state.index = 0;
        state.ram[usize::from(REG_B)] &= !REG_B_RESET_CLEARS;
    }
    fn migrate(&self) -> Migrator<'_> {
        Migrator::NonMigratable
    }
}

/// CMOS RAM bytes that tell guest firmware how much memory there is.
///
/// - `low_mem_bytes`: Memory below 32-bit boundary, must be != 0
/// - `high_mem_bytes`: Memory above 32-bit boundary
///
/// Size(s) must be aligned to 4KiB.
pub fn memsize_nvram(low_mem_bytes: u32, high_mem_bytes: u64) -> Vec<(u8, u8)> {
    assert_ne!(low_mem_bytes, 0, "low-mem must not be zero");
    assert_eq!(low_mem_bytes & 0xfff, 0, "low-mem must be 4KiB aligned");
    assert_eq!(high_mem_bytes & 0xfff, 0, "high-mem must be 4KiB aligned");

    // We mimic the CMOS layout of qemu (expected by OVMF) when it comes to
    // communicating the sizing of instance memory:
    //
    // - 0x15-0x16: Base memory in KiB (0-1MiB, less 384KiB BDA)
    // - 0x17-0x18: Extended memory in KiB (1MiB-64MiB)
    // - 0x30-0x31: Extended memory (duplicate)
    // - 0x34-0x35: Low-mem, less 16MiB, in 64KiB units
    // - 0x5b-0x5d: High-mem in 64KiB units

    const CMOS_OFF_MEM_BASE: u8 = 0x15;
    const CMOS_OFF_MEM_EXT: u8 = 0x17;
    const CMOS_OFF_MEM_EXT_DUP: u8 = 0x30;
    const CMOS_OFF_MEM_LOW: u8 = 0x34;
    const CMOS_OFF_MEM_HIGH: u8 = 0x5b;

    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;
    const CHUNK: usize = 64 * KIB;

    // Convert for convenience
    let low_mem = low_mem_bytes as usize;
    let high_mem = high_mem_bytes as usize;

    let mut out = Vec::new();
    let mut put = |offset: u8, bytes: &[u8]| {
        out.extend(
            bytes.iter().enumerate().map(|(i, b)| (offset + i as u8, *b)),
        );
    };

    // First 1MiB, less 384KiB
    put(
        CMOS_OFF_MEM_BASE,
        &u16::min((low_mem / KIB) as u16, 640).to_le_bytes(),
    );

    // Next 64MiB
    if low_mem > MIB {
        let ext = (((low_mem - MIB) / KIB) as u16).to_le_bytes();
        put(CMOS_OFF_MEM_EXT, &ext);
        // ... and in the duplicate location
        put(CMOS_OFF_MEM_EXT_DUP, &ext);
    }

    // Low-mem, less 16MiB
    if low_mem > 16 * MIB {
        let low = (((low_mem - 16 * MIB) / CHUNK) as u16).to_le_bytes();
        put(CMOS_OFF_MEM_LOW, &low);
    }

    // High-mem
    if high_mem > 0 {
        // If high_mem is 1TiB or larger, the division below produces a
        // number that overflows the 24 bits available at
        // `CMOS_OFF_MEM_HIGH`. Clamp the value so guests aren't subjected
        // to arbitrary wrapping. OVMF is told about the highmem layout via
        // E820 table anyway, so the only thing that might care about these
        // bytes are guest OSes that check the RTC CMOS bytes directly.
        let chunks = std::cmp::min(high_mem / CHUNK, u32::MAX as usize) as u32;
        put(CMOS_OFF_MEM_HIGH, &chunks.to_le_bytes()[..3]);
    }

    out
}

/// Converts days since the Unix epoch to a (year, month, day) civil date.
///
/// This and its inverse are Howard Hinnant's `civil_from_days` and
/// `days_from_civil`, from "chrono-Compatible Low-Level Date Algorithms".
fn civil_from_days(days: i64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year as u64, month as u64, day as u64)
}

/// Converts a civil date to days since the Unix epoch. A day number past the
/// end of the month gives a day in the following month.
fn days_from_civil(year: u64, month: u64, day: u64) -> i64 {
    let (year, month, day) = (year as i64, month as i64, day as i64);
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
    }

    #[test]
    fn reads_set_time_in_bcd() {
        let mut state = State::new();
        // 2026-12-03 14:05:09 UTC
        state.set_time(Duration::from_secs(1_796_306_709));
        assert_eq!(state.read(REG_YEAR), 0x26);
        assert_eq!(state.read(REG_CENTURY), 0x20);
        assert_eq!(state.read(REG_MONTH), 0x12);
        assert_eq!(state.read(REG_MDAY), 0x03);
        assert_eq!(state.read(REG_HOUR), 0x14);
        assert_eq!(state.read(REG_MIN), 0x05);
    }

    #[test]
    fn dates_round_trip() {
        for days in [0, 58, 59, 789, 19_782, 20_454, 47_540] {
            let (year, month, day) = civil_from_days(days);
            assert_eq!(days_from_civil(year, month, day), days);
        }
    }

    #[test]
    fn guest_sets_the_time_under_the_set_bit() {
        let mut state = State::new();
        state.set_time(Duration::from_secs(1_796_306_709));

        // 2031-02-28 23:59:58, written in the order Linux uses.
        state.write(REG_B, REG_B_24H | REG_B_SET);
        for (reg, val) in [
            (REG_YEAR, 0x31),
            (REG_MONTH, 0x02),
            (REG_MDAY, 0x28),
            (REG_HOUR, 0x23),
            (REG_MIN, 0x59),
            (REG_SEC, 0x58),
        ] {
            state.write(reg, val);
        }
        // While SET is on, the time is held, and the registers still read what
        // was written.
        assert_eq!(state.read(REG_SEC), 0x58);
        state.write(REG_B, REG_B_24H);

        let want =
            Time { year: 2031, month: 2, day: 28, hour: 23, min: 59, sec: 58 };
        let want = want.to_secs().unwrap();
        let got = state.clock_secs();
        assert!((want..want + 2).contains(&got), "{got} is not {want}");

        // The first second ends half a second after the guest clears SET.
        let set = State::host_now_ns();
        let ns = set + state.offset_ns - i128::from(want) * NS_PER_SEC;
        let next = SET_TO_NEXT_SECOND.as_nanos() as i128;
        assert!((next..next + NS_PER_SEC / 10).contains(&ns), "{ns}");
    }

    // Linux writes the year, the month, and then the day. With the month
    // written and the day not yet written, the date is February 31.
    #[test]
    fn a_date_is_checked_only_when_set_clears() {
        let mut state = State::new();
        // 2026-01-31 12:00:00 UTC
        state.set_time(Duration::from_secs(1_769_860_800));
        state.write(REG_B, REG_B_24H | REG_B_SET);
        state.write(REG_MONTH, 0x02);
        state.write(REG_MDAY, 0x01);
        state.write(REG_B, REG_B_24H);
        assert_eq!(state.read(REG_MONTH), 0x02);
        assert_eq!(state.read(REG_MDAY), 0x01);
        assert_eq!(state.read(REG_YEAR), 0x26);
    }

    #[test]
    fn a_time_that_does_not_exist_is_discarded() {
        let mut state = State::new();
        // 2026-12-03 14:05:09 UTC
        state.set_time(Duration::from_secs(1_796_306_709));
        state.write(REG_B, REG_B_24H | REG_B_SET);
        // 0x6a is not BCD, and the write is ignored.
        state.write(REG_MIN, 0x6a);
        assert_eq!(state.read(REG_MIN), 0x05);
        // December has no 32nd. The register holds the value until SET clears.
        state.write(REG_MDAY, 0x32);
        state.write(REG_HOUR, 0x09);
        assert_eq!(state.read(REG_MDAY), 0x32);
        state.write(REG_B, REG_B_24H);
        assert_eq!(state.read(REG_MDAY), 0x03);
        assert_eq!(state.read(REG_HOUR), 0x14);
    }

    #[test]
    fn a_read_of_register_a_records_the_time() {
        let mut state = State::new();
        // 2026-12-03 14:05:09 UTC
        state.set_time(Duration::from_secs(1_796_306_709));
        state.read(REG_A);
        // Move the clock an hour ahead without going through `set_time`, which
        // would discard the recorded time. This stands in for a second that
        // ends between two of the guest's reads.
        state.offset_ns += 3600 * NS_PER_SEC;
        assert_eq!(state.read(REG_HOUR), 0x14);
        assert_eq!(state.read(REG_MIN), 0x05);

        // The next read of register A records the new time.
        state.read(REG_A);
        assert_eq!(state.read(REG_HOUR), 0x15);

        // The recorded time is not used once it is older than its lifetime.
        state.offset_ns += 3600 * NS_PER_SEC;
        std::thread::sleep(LATCH_LIFETIME);
        assert_eq!(state.read(REG_HOUR), 0x16);
    }

    #[test]
    fn hours_in_twelve_hour_mode() {
        let mut state = State::new();
        state.write(REG_B, REG_B_SET);
        // 2026-12-03 14:05:09 UTC
        state.set_time(Duration::from_secs(1_796_306_709));
        assert_eq!(state.read(REG_HOUR), 0x02 | HOUR_PM);

        // Midnight is 12 AM, and noon is 12 PM.
        state.write(REG_HOUR, 0x12);
        assert_eq!(state.now().hour, 0);
        state.write(REG_HOUR, 0x12 | HOUR_PM);
        assert_eq!(state.now().hour, 12);
        state.write(REG_HOUR, 0x11 | HOUR_PM);
        assert_eq!(state.now().hour, 23);
    }

    #[test]
    fn ram_round_trips_through_ports() {
        let pio = PioBus::new();
        let rtc = Mc146818::create();
        rtc.attach(&pio);
        pio.handle_out(ibmpc::PORT_RTC_INDEX, 1, 0x34).unwrap();
        pio.handle_out(ibmpc::PORT_RTC_DATA, 1, 0xab).unwrap();
        let val = pio.handle_in(ibmpc::PORT_RTC_DATA, 1).unwrap();
        assert_eq!(val as u8, 0xab);
    }

    #[test]
    fn reset_keeps_ram_and_clears_interrupt_enables() {
        let rtc = Mc146818::create();
        rtc.write_nvram(0x34, 0xab);
        rtc.write_nvram(REG_B, 0x7a);
        rtc.reset();
        let mut state = rtc.state.lock().unwrap();
        assert_eq!(state.read(0x34), 0xab);
        assert_eq!(state.read(REG_B), 0x02);
    }

    #[test]
    fn memsize_layout() {
        // 32MiB below 4GiB and 6GiB above.
        let bytes = memsize_nvram(32 << 20, 6 << 30);
        let at = |off: u8| bytes.iter().find(|(o, _)| *o == off).unwrap().1;
        assert_eq!(u16::from_le_bytes([at(0x15), at(0x16)]), 640);
        assert_eq!(u16::from_le_bytes([at(0x17), at(0x18)]), 0x7c00);
        assert_eq!(u16::from_le_bytes([at(0x30), at(0x31)]), 0x7c00);
        assert_eq!(u16::from_le_bytes([at(0x34), at(0x35)]), 0x0100);
        assert_eq!([at(0x5b), at(0x5c), at(0x5d)], [0x00, 0x80, 0x01]);
    }
}
