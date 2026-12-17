//! CPU-core override control for MSI LGA1700 boards using a Richtek RT3628AE VRM controller
//! (e.g. PRO Z790-P WIFI DDR4 / MS-7E06) behind the Nuvoton EC I2C mailbox.
//!
//! Unlike MSI boards with a Renesas PMBus regulator at 0xC6 (e.g. Z790 MPOWER), RT3628AE boards
//! expose a dual-rail IMVP9.1 register map at 7-bit 0x21 (8-bit 0x42) or 7-bit 0x20 (8-bit 0x40):
//!
//! - `0x24` (`EN_VFIX_CORE`): bit 0 enables Fixed VID mode (ignoring SVID SetVID/SetPS).
//! - `0x25` (`VFIX_LSB_CORE`): lower 8 bits of 9-bit `VFIX[8:0]`.
//! - `0x26` (`VFIX_MSB_CORE`): bit 0 is bit 8 of `VFIX[8:0]`.
//! - Datasheet update order: write `0x25` (LSB) first, then immediately `0x26` (MSB). The
//!   controller atomically latches both bytes on the `0x26` write and slews at half fast rate.
//! - IMVP9.1 VID1 (5 mV/step) encoding: `V = 0.245 + code * 0.005` (`71..=295` -> `0.600..=1.720 V`).

use std::fmt;
use std::sync::Mutex;

use anyhow::{Result, anyhow, bail};

use super::ec_mailbox::EcMailbox;
use super::native;
use super::super_io::{NamedMutex, with_finally};

/// Candidate 8-bit I2C addresses per the RT3628AE `SET1` pin table (7-bit 0x21, 0x20).
const ADDRESSES: [u8; 2] = [0x42, 0x40];

// Core rail configuration registers
const R_LL_SEL_CORE: u8 = 0x22;
const R_EN_VFIX_CORE: u8 = 0x24;
const R_VFIX_LSB_CORE: u8 = 0x25;
const R_VFIX_MSB_CORE: u8 = 0x26;
const R_EN_PRT_CORE: u8 = 0x27;

// AXG rail mirror registers (read-only fingerprinting)
const R_EN_VFIX_AXG: u8 = 0x44;
const R_VFIX_MSB_AXG: u8 = 0x46;
const R_EN_PRT_AXG: u8 = 0x47;

// Unimplemented gaps in the RT3628AE register map that read 0xFF
const GAP_REGISTERS: [u8; 3] = [0x08, 0x2B, 0x4B];

// IMVP9.1 VID1 (5 mV/step, DAC_SEL = 0)
const VID1_BASE_V: f64 = 0.245;
const VID1_STEP_V: f64 = 0.005;
/// 0.600 V = 0.245 + 71 * 0.005
const CODE_MIN: u16 = 71;
/// 1.720 V = 0.245 + 295 * 0.005
const CODE_MAX: u16 = 295;
/// Maximum allowed discrepancy between decoded Fixed VID and Super I/O Vcore at startup.
/// Rejects boards configured for 10 mV/step (VID2) or a different chip.
const STARTUP_VCORE_TOLERANCE_V: f64 = 0.150;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RichtekState {
    pub en_vfix: bool,
    pub code: u16,
}

impl RichtekState {
    pub fn programmed_volts(&self) -> f64 {
        decode_vid1(self.code)
    }

    pub fn target_volts(&self) -> Option<f64> {
        self.en_vfix.then(|| self.programmed_volts())
    }
}

impl fmt::Display for RichtekState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.en_vfix {
            write!(f, "Fixed VID {:.3} V (code 0x{:03X})", self.programmed_volts(), self.code)
        } else {
            write!(f, "Adaptive/SVID (stored code 0x{:03X} = {:.3} V)", self.code, self.programmed_volts())
        }
    }
}

pub fn decode_vid1(code: u16) -> f64 {
    VID1_BASE_V + (code as f64) * VID1_STEP_V
}

pub fn encode_vid1(volts: f64) -> Result<u16> {
    if !volts.is_finite() {
        bail!("Core voltage must be a finite number.");
    }
    if !(0.600..=1.720).contains(&volts) {
        bail!("Core voltage {volts:.3} V is outside the 0.600-1.720 V control range.");
    }
    let steps = ((volts - VID1_BASE_V) / VID1_STEP_V).round_ties_even();
    let code = steps as i32;
    if !(CODE_MIN as i32..=CODE_MAX as i32).contains(&code) {
        bail!("Encoded Richtek VID code {code} is outside the verified range ({CODE_MIN}..={CODE_MAX}).");
    }
    Ok(code as u16)
}

struct Inner {
    verified_baseline: RichtekState,
    last_verified_state: RichtekState,
    target_read_failed: bool,
    target_read_status: String,
}

pub struct MsiRichtekCoreVoltage {
    address: u8,
    mailbox: EcMailbox,
    ec_mutex: Option<NamedMutex>,
    op_lock: Mutex<()>,
    inner: Mutex<Inner>,
}

impl MsiRichtekCoreVoltage {
    /// Strict read-only startup detection across the RT3628AE's two I2C addresses (0x42, 0x40).
    pub fn try_create(mailbox: &EcMailbox, measured_vcore: Option<f64>) -> (Option<Self>, String) {
        Self::try_create_with_mutex(mailbox, measured_vcore, NamedMutex::create(Some(r"Global\Access_EC")).ok())
    }

    fn try_create_with_mutex(
        mailbox: &EcMailbox,
        measured_vcore: Option<f64>,
        ec_mutex: Option<NamedMutex>,
    ) -> (Option<Self>, String) {
        let strict_mb = mailbox.with_strict_io();
        let Some(mtx) = ec_mutex.as_ref() else {
            return (None, "Richtek EC mutex unavailable; control left disabled.".into());
        };
        if !mtx.wait(500) {
            return (None, "Timed out waiting for Global\\Access_EC; Richtek probe skipped.".into());
        }
        let mut last_reason = String::from("No Richtek RT3628AE answered at EC-I2C 0x42 or 0x40.");
        let mut found: Option<(u8, RichtekState)> = None;
        let probe_res = (|| -> Result<()> {
            for addr in ADDRESSES {
                match Self::probe_address(&strict_mb, addr, measured_vcore)? {
                    Ok(state) => {
                        found = Some((addr, state));
                        break;
                    }
                    Err(reason) => last_reason = reason,
                }
            }
            Ok(())
        })();
        let release_res = mtx.release();
        if let Err(e) = with_finally(probe_res, release_res) {
            return (None, format!("Richtek RT3628AE probe failed: {e}"));
        }
        let Some((address, baseline)) = found else {
            return (None, last_reason);
        };
        let status = format!(
            "Richtek RT3628AE at EC-I2C 0x{address:02X} (7-bit 0x{:02X}): {baseline} (5 mV steps).",
            address >> 1
        );
        let ctl = Self {
            address,
            mailbox: strict_mb,
            ec_mutex,
            op_lock: Mutex::new(()),
            inner: Mutex::new(Inner {
                verified_baseline: baseline,
                last_verified_state: baseline,
                target_read_failed: false,
                target_read_status: status.clone(),
            }),
        };
        (Some(ctl), status)
    }

    /// Strict read-only structural and scale validation at one 8-bit address.
    /// `Ok(Ok(state))` = verified RT3628AE; `Ok(Err(reason))` = declined; `Err(e)` = transport fault.
    fn probe_address(
        mb: &EcMailbox,
        addr: u8,
        measured_vcore: Option<f64>,
    ) -> Result<std::result::Result<RichtekState, String>> {
        let Some(en_core) = mb.read_byte(addr, R_EN_VFIX_CORE)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: EN_VFIX_CORE read timed out.")));
        };
        let Some(lsb_core) = mb.read_byte(addr, R_VFIX_LSB_CORE)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: VFIX_LSB_CORE read timed out.")));
        };
        let Some(msb_core) = mb.read_byte(addr, R_VFIX_MSB_CORE)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: VFIX_MSB_CORE read timed out.")));
        };
        let Some(prt_core) = mb.read_byte(addr, R_EN_PRT_CORE)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: EN_PRT_CORE read timed out.")));
        };
        // Empty MSI EC-I2C addresses read 0x00 everywhere; unpopulated buses can read 0xFF.
        if prt_core == 0x00 || prt_core == 0xFF {
            return Ok(Err(format!(
                "No Richtek RT3628AE at EC-I2C 0x{addr:02X} (EN_PRT_CORE=0x{prt_core:02X})."
            )));
        }
        if en_core > 1 || msb_core > 1 {
            return Ok(Err(format!(
                "EC-I2C 0x{addr:02X} failed RT3628AE bit check (EN_VFIX=0x{en_core:02X}, MSB=0x{msb_core:02X})."
            )));
        }
        let Some(ll_sel) = mb.read_byte(addr, R_LL_SEL_CORE)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: LL_SEL_CORE read timed out.")));
        };
        if ll_sel > 0x07 {
            return Ok(Err(format!(
                "EC-I2C 0x{addr:02X} failed RT3628AE LL_SEL_CORE check (0x{ll_sel:02X})."
            )));
        }
        // Check AXG mirror rail and unimplemented 0xFF register gaps to confirm RT3628AE layout.
        let Some(en_axg) = mb.read_byte(addr, R_EN_VFIX_AXG)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: EN_VFIX_AXG read timed out.")));
        };
        let Some(msb_axg) = mb.read_byte(addr, R_VFIX_MSB_AXG)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: VFIX_MSB_AXG read timed out.")));
        };
        let Some(prt_axg) = mb.read_byte(addr, R_EN_PRT_AXG)? else {
            return Ok(Err(format!("EC-I2C 0x{addr:02X}: EN_PRT_AXG read timed out.")));
        };
        if en_axg > 1 || msb_axg > 1 || prt_axg == 0x00 || prt_axg == 0xFF {
            return Ok(Err(format!(
                "EC-I2C 0x{addr:02X} failed RT3628AE AXG rail fingerprint (en=0x{en_axg:02X}, msb=0x{msb_axg:02X}, prt=0x{prt_axg:02X})."
            )));
        }
        for gap in GAP_REGISTERS {
            if mb.read_byte(addr, gap)? != Some(0xFF) {
                return Ok(Err(format!(
                    "EC-I2C 0x{addr:02X} failed RT3628AE register-map gap check at 0x{gap:02X}."
                )));
            }
        }

        let code = ((msb_core as u16) << 8) | (lsb_core as u16);
        let state = RichtekState { en_vfix: en_core == 1, code };
        let decoded = state.programmed_volts();
        if state.en_vfix {
            if !(CODE_MIN..=CODE_MAX).contains(&code) {
                return Ok(Err(format!(
                    "RT3628AE at 0x{addr:02X} Fixed VID code 0x{code:03X} ({decoded:.3} V) is outside 0.600-1.720 V; control left disabled."
                )));
            }
            if let Some(vcore) = measured_vcore.filter(|v| (0.4..=2.5).contains(v)) {
                if (decoded - vcore).abs() > STARTUP_VCORE_TOLERANCE_V {
                    return Ok(Err(format!(
                        "RT3628AE at 0x{addr:02X} decoded {decoded:.3} V (VID1 5 mV) disagrees with measured Vcore {vcore:.3} V; scale unverified, control left disabled."
                    )));
                }
            }
        } else if code != 0 && !(1..=CODE_MAX).contains(&code) {
            return Ok(Err(format!(
                "RT3628AE at 0x{addr:02X} stored VFIX code 0x{code:03X} is outside verified VID1 range."
            )));
        }
        Ok(Ok(state))
    }

    pub fn address(&self) -> u8 {
        self.address
    }

    pub fn verified_baseline(&self) -> RichtekState {
        native::lock(&self.inner).verified_baseline
    }

    pub fn target_read_failed(&self) -> bool {
        native::lock(&self.inner).target_read_failed
    }

    pub fn target_read_status(&self) -> String {
        native::lock(&self.inner).target_read_status.clone()
    }

    fn with_bus<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        let _op = native::lock(&self.op_lock);
        let Some(mtx) = self.ec_mutex.as_ref() else {
            bail!("Richtek EC mutex unavailable.");
        };
        if !mtx.wait(500) {
            bail!("Timed out waiting for Global\\Access_EC.");
        }
        let body = work();
        with_finally(body, mtx.release())
    }

    fn read_state_locked(&self) -> Result<RichtekState> {
        let en = self
            .mailbox
            .read_byte(self.address, R_EN_VFIX_CORE)?
            .ok_or_else(|| anyhow!("RT3628AE EN_VFIX_CORE read failed"))?;
        let lsb = self
            .mailbox
            .read_byte(self.address, R_VFIX_LSB_CORE)?
            .ok_or_else(|| anyhow!("RT3628AE VFIX_LSB_CORE read failed"))?;
        let msb = self
            .mailbox
            .read_byte(self.address, R_VFIX_MSB_CORE)?
            .ok_or_else(|| anyhow!("RT3628AE VFIX_MSB_CORE read failed"))?;
        if en > 1 || msb > 1 {
            bail!("RT3628AE returned invalid state bytes (en=0x{en:02X}, msb=0x{msb:02X}).");
        }
        Ok(RichtekState { en_vfix: en == 1, code: ((msb as u16) << 8) | (lsb as u16) })
    }

    /// Writes `VFIX_LSB_CORE` (0x25) followed immediately by `VFIX_MSB_CORE` (0x26) per the
    /// RT3628AE datasheet atomic-latch rule, then verifies both bytes read back.
    fn write_code_locked(&self, code: u16) -> Result<()> {
        if !(CODE_MIN..=CODE_MAX).contains(&code) {
            bail!("RT3628AE code 0x{code:03X} outside verified range.");
        }
        let lsb = (code & 0xFF) as u8;
        let msb = ((code >> 8) & 1) as u8;
        if !self.mailbox.write_byte(self.address, R_VFIX_LSB_CORE, lsb)? {
            bail!("RT3628AE VFIX_LSB_CORE write (0x{lsb:02X}) failed.");
        }
        if !self.mailbox.write_byte(self.address, R_VFIX_MSB_CORE, msb)? {
            bail!("RT3628AE VFIX_MSB_CORE write (0x{msb:02X}) failed.");
        }
        let rb_lsb = self.mailbox.read_byte(self.address, R_VFIX_LSB_CORE)?;
        let rb_msb = self.mailbox.read_byte(self.address, R_VFIX_MSB_CORE)?;
        if rb_lsb != Some(lsb) || rb_msb != Some(msb) {
            bail!(
                "RT3628AE VFIX write 0x{code:03X} did not read back (read lsb={rb_lsb:02X?}, msb={rb_msb:02X?})."
            );
        }
        Ok(())
    }

    fn write_en_vfix_locked(&self, enable: bool) -> Result<()> {
        let want = if enable { 1u8 } else { 0u8 };
        if !self.mailbox.write_byte(self.address, R_EN_VFIX_CORE, want)? {
            bail!("RT3628AE EN_VFIX_CORE write (0x{want:02X}) failed.");
        }
        let rb = self.mailbox.read_byte(self.address, R_EN_VFIX_CORE)?;
        if rb != Some(want) {
            bail!("RT3628AE EN_VFIX_CORE write 0x{want:02X} did not read back (read {rb:02X?}).");
        }
        Ok(())
    }

    fn restore_locked(&self, target: RichtekState) -> Result<()> {
        if target.en_vfix {
            self.write_code_locked(target.code)?;
            self.write_en_vfix_locked(true)?;
        } else {
            self.write_en_vfix_locked(false)?;
            if (CODE_MIN..=CODE_MAX).contains(&target.code) {
                let _ = self.write_code_locked(target.code);
            }
        }
        Ok(())
    }

    /// Reads the live Fixed VID target (`None` when in Adaptive/SVID mode).
    pub fn read_target_volts(&self) -> Result<Option<f64>> {
        match self.with_bus(|| self.read_state_locked()) {
            Ok(state) => {
                let mut inner = native::lock(&self.inner);
                inner.last_verified_state = state;
                inner.target_read_failed = false;
                inner.target_read_status = format!("RT3628AE: {state}");
                Ok(state.target_volts())
            }
            Err(e) => {
                let mut inner = native::lock(&self.inner);
                inner.target_read_failed = true;
                inner.target_read_status = format!("Core target not read: {e}");
                Err(e)
            }
        }
    }

    /// Reads the current full state (used by pair transactions to snapshot before a write).
    pub fn read_state(&self) -> Result<RichtekState> {
        self.with_bus(|| self.read_state_locked())
    }

    /// Programs a Fixed VID target on the RT3628AE (5 mV steps).
    /// Always writes `0x25`/`0x26` BEFORE enabling `0x24 = 1` so adaptive->override transitions
    /// never glitch to a stale stored code. Rolls back on any readback failure.
    pub fn set_override(&self, volts: f64) -> Result<RichtekState> {
        let code = encode_vid1(volts)?;
        self.with_bus(|| {
            let before = self.read_state_locked()?;
            let write_res = (|| -> Result<()> {
                self.write_code_locked(code)?;
                if !before.en_vfix {
                    self.write_en_vfix_locked(true)?;
                }
                Ok(())
            })();
            if let Err(err) = write_res {
                let _ = self.restore_locked(before);
                return Err(err);
            }
            let after = self.read_state_locked()?;
            let mut inner = native::lock(&self.inner);
            inner.last_verified_state = after;
            inner.target_read_failed = false;
            inner.target_read_status = format!("RT3628AE: {after}");
            Ok(after)
        })
    }

    /// Disables Fixed VID mode so the RT3628AE returns to tracking CPU SVID.
    pub fn disable_override(&self) -> Result<()> {
        self.with_bus(|| {
            self.write_en_vfix_locked(false)?;
            let after = self.read_state_locked()?;
            let mut inner = native::lock(&self.inner);
            inner.last_verified_state = after;
            inner.target_read_failed = false;
            inner.target_read_status = format!("RT3628AE: {after}");
            Ok(())
        })
    }

    /// Restores a previously captured [`RichtekState`].
    pub fn restore(&self, state: RichtekState) -> Result<()> {
        self.with_bus(|| {
            self.restore_locked(state)?;
            let after = self.read_state_locked()?;
            let mut inner = native::lock(&self.inner);
            inner.last_verified_state = after;
            inner.target_read_failed = false;
            inner.target_read_status = format!("RT3628AE: {after}");
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as StdMutex};

    use crate::hw::KernelDriver;
    use crate::hw::super_io::{SuperIo, SuperIoKind};

    /// Minimal fake driver simulating the MSI EC I2C mailbox with an addressable byte-register map.
    struct FakeEcBus {
        regs: HashMap<(u8, u8), u8>,
        ec_ram: HashMap<u16, u8>,
        ec_page: u8,
        ec_index: u8,
        writes: Vec<(u8, u8, u8)>,
        pending_lsb: Option<u8>,
        fail_msb_latch: bool,
    }

    impl FakeEcBus {
        fn new_rt3628(addr: u8, en_vfix: u8, code: u16) -> Self {
            let mut regs = HashMap::new();
            // Core phase CBGs + 0xFF gaps
            for r in 0x00..=0x07 {
                regs.insert((addr, r), 0x03);
            }
            for r in 0x08..=0x0F {
                regs.insert((addr, r), 0xFF);
            }
            regs.insert((addr, R_LL_SEL_CORE), 0x03);
            regs.insert((addr, R_EN_VFIX_CORE), en_vfix);
            regs.insert((addr, R_VFIX_LSB_CORE), (code & 0xFF) as u8);
            regs.insert((addr, R_VFIX_MSB_CORE), ((code >> 8) & 1) as u8);
            regs.insert((addr, R_EN_PRT_CORE), 0x5F);
            regs.insert((addr, 0x2B), 0xFF);
            regs.insert((addr, R_EN_VFIX_AXG), 0x00);
            regs.insert((addr, 0x45), 0x83);
            regs.insert((addr, R_VFIX_MSB_AXG), 0x00);
            regs.insert((addr, R_EN_PRT_AXG), 0x5F);
            regs.insert((addr, 0x4B), 0xFF);
            let mut ec_ram = HashMap::new();
            ec_ram.insert(0x460, 0x80); // DOORBELL_IDLE
            Self {
                regs,
                ec_ram,
                ec_page: 0xFF,
                ec_index: 0,
                writes: Vec::new(),
                pending_lsb: None,
                fail_msb_latch: false,
            }
        }
    }

    struct FakeDriver(StdMutex<FakeEcBus>);

    impl FakeDriver {
        fn new(bus: FakeEcBus) -> Arc<Self> {
            Arc::new(Self(StdMutex::new(bus)))
        }
    }

    impl KernelDriver for FakeDriver {
        fn name(&self) -> String {
            "FakeDriver".into()
        }
        fn is_open(&self) -> bool {
            true
        }
        fn last_error(&self) -> Option<String> {
            None
        }
        fn read_msr(&self, _: u32, _: i32) -> Option<u64> {
            None
        }
        fn write_msr(&self, _: u32, _: u64, _: i32) -> bool {
            false
        }
        fn read_io_port_byte(&self, port: u16) -> Result<u8> {
            let s = self.0.lock().unwrap();
            match port {
                0x0A24 => Ok(s.ec_page),
                0x0A25 => Ok(s.ec_index),
                0x0A26 => {
                    let ec_addr = ((s.ec_page as u16) << 8) | (s.ec_index as u16);
                    Ok(*s.ec_ram.get(&ec_addr).unwrap_or(&0))
                }
                _ => Ok(0),
            }
        }
        fn write_io_port_byte(&self, port: u16, value: u8) -> Result<()> {
            let mut s = self.0.lock().unwrap();
            match port {
                0x0A24 => s.ec_page = value,
                0x0A25 => s.ec_index = value,
                0x0A26 => {
                    let ec_addr = ((s.ec_page as u16) << 8) | (s.ec_index as u16);
                    s.ec_ram.insert(ec_addr, value);
                    if ec_addr == 0x460 && value == 0xC0 {
                        let cmd = *s.ec_ram.get(&0x463).unwrap_or(&0);
                        let addr = *s.ec_ram.get(&0x465).unwrap_or(&0);
                        let reg = *s.ec_ram.get(&0x466).unwrap_or(&0);
                        if cmd == 0x82 {
                            let b = *s.regs.get(&(addr, reg)).unwrap_or(&0);
                            s.ec_ram.insert(0x4B0, b);
                        } else if cmd == 0x02 {
                            let w = *s.ec_ram.get(&0x470).unwrap_or(&0);
                            s.writes.push((addr, reg, w));
                            // Emulate RT3628AE datasheet atomic LSB(0x25) -> MSB(0x26) latch.
                            if reg == R_VFIX_LSB_CORE {
                                s.pending_lsb = Some(w);
                            } else if reg == R_VFIX_MSB_CORE {
                                if let Some(lsb) = s.pending_lsb.take() {
                                    if !s.fail_msb_latch {
                                        s.regs.insert((addr, R_VFIX_LSB_CORE), lsb);
                                        s.regs.insert((addr, R_VFIX_MSB_CORE), w);
                                    }
                                }
                            } else {
                                s.pending_lsb = None;
                                s.regs.insert((addr, reg), w);
                            }
                        }
                        s.ec_ram.insert(0x460, 0x80);
                    } else if ec_addr == 0x460 && value == 0x88 {
                        s.ec_ram.insert(0x460, 0x80);
                    }
                }
                _ => {}
            }
            Ok(())
        }
        fn read_io_port_word(&self, _: u16) -> Result<u16> {
            Ok(0)
        }
        fn read_io_port_dword(&self, _: u16) -> Result<u32> {
            Ok(0)
        }
        fn write_io_port_word(&self, _: u16, _: u16) -> Result<()> {
            Ok(())
        }
        fn write_io_port_dword(&self, _: u16, _: u32) -> Result<()> {
            Ok(())
        }
        fn read_pci_config(&self, _: u8, _: u8, _: u8, _: u16) -> Option<u32> {
            None
        }
        fn write_pci_config(&self, _: u8, _: u8, _: u8, _: u16, _: u32) -> bool {
            false
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn make_mb(drv: &Arc<FakeDriver>) -> EcMailbox {
        let kd: Arc<dyn KernelDriver> = drv.clone();
        let sio = SuperIo::reuse_verified_msi_ec_address(&kd, 0x4E, 0x0A20, "Nuvoton NCT6687D")
            .unwrap()
            .replace_isa_mutex_for_test(Some(NamedMutex::create(None).unwrap()))
            .replace_kind_for_test(SuperIoKind::NuvotonEc);
        EcMailbox::new(Arc::new(sio))
    }

    #[test]
    fn vid1_encoding_matches_imvp9_5mv_table() {
        assert_eq!(encode_vid1(0.600).unwrap(), 71);
        assert!((decode_vid1(71) - 0.600).abs() < 1e-9);
        assert_eq!(encode_vid1(1.310).unwrap(), 0xD5);
        assert!((decode_vid1(0xD5) - 1.310).abs() < 1e-9);
        assert_eq!(encode_vid1(1.520).unwrap(), 0xFF);
        assert_eq!(encode_vid1(1.525).unwrap(), 0x100);
        assert_eq!(encode_vid1(1.720).unwrap(), 295);
        assert!(encode_vid1(0.599).is_err());
        assert!(encode_vid1(1.721).is_err());
        assert!(encode_vid1(f64::NAN).is_err());
    }

    #[test]
    fn startup_detects_rt3628_at_0x42_and_verifies_vcore_scale() {
        let drv = FakeDriver::new(FakeEcBus::new_rt3628(0x42, 1, 0x0D5));
        let mb = make_mb(&drv);
        let (ctl, status) = MsiRichtekCoreVoltage::try_create_with_mutex(
            &mb,
            Some(1.308),
            NamedMutex::create(None).ok(),
        );
        let ctl = ctl.expect(&status);
        assert_eq!(ctl.address(), 0x42);
        assert_eq!(ctl.verified_baseline(), RichtekState { en_vfix: true, code: 0x0D5 });
        assert!((ctl.read_target_volts().unwrap().unwrap() - 1.310).abs() < 1e-9);
        assert!(drv.0.lock().unwrap().writes.is_empty(), "startup probe must be read-only");
    }

    #[test]
    fn startup_rejects_scale_mismatch_and_empty_bus() {
        // Measured Vcore 1.85 V vs decoded 1.310 V -> must fail closed (could be VID2 10 mV).
        let drv = FakeDriver::new(FakeEcBus::new_rt3628(0x42, 1, 0x0D5));
        let mb = make_mb(&drv);
        let (ctl, status) = MsiRichtekCoreVoltage::try_create_with_mutex(
            &mb,
            Some(1.850),
            NamedMutex::create(None).ok(),
        );
        assert!(ctl.is_none(), "scale mismatch must be rejected: {status}");

        // Empty bus (all 0x00) must be rejected.
        let empty = FakeDriver::new(FakeEcBus {
            regs: HashMap::new(),
            ec_ram: HashMap::from([(0x460, 0x80)]),
            ec_page: 0xFF,
            ec_index: 0,
            writes: Vec::new(),
            pending_lsb: None,
            fail_msb_latch: false,
        });
        let (ctl, _) = MsiRichtekCoreVoltage::try_create_with_mutex(
            &make_mb(&empty),
            Some(1.308),
            NamedMutex::create(None).ok(),
        );
        assert!(ctl.is_none());
    }

    #[test]
    fn override_writes_lsb_then_msb_across_9bit_boundary_and_before_enabling() {
        // Start in Adaptive mode (EN_VFIX = 0, stored code 0x83 = 0.900 V).
        let drv = FakeDriver::new(FakeEcBus::new_rt3628(0x42, 0, 0x083));
        let mb = make_mb(&drv);
        let (ctl, status) = MsiRichtekCoreVoltage::try_create_with_mutex(
            &mb,
            Some(1.250),
            NamedMutex::create(None).ok(),
        );
        let ctl = ctl.expect(&status);
        assert_eq!(ctl.read_target_volts().unwrap(), None);

        // Program 1.530 V (code 0x101: LSB=0x01, MSB=0x01). Must write LSB, then MSB, then EN=1.
        let after = ctl.set_override(1.530).unwrap();
        assert_eq!(after, RichtekState { en_vfix: true, code: 0x101 });
        assert_eq!(
            drv.0.lock().unwrap().writes,
            vec![(0x42, R_VFIX_LSB_CORE, 0x01), (0x42, R_VFIX_MSB_CORE, 0x01), (0x42, R_EN_VFIX_CORE, 0x01)]
        );
    }

    #[test]
    fn failed_msb_latch_returns_error_and_leaves_previous_state() {
        let mut bus = FakeEcBus::new_rt3628(0x42, 1, 0x0D5);
        bus.fail_msb_latch = true;
        let drv = FakeDriver::new(bus);
        let mb = make_mb(&drv);
        let (ctl, status) = MsiRichtekCoreVoltage::try_create_with_mutex(
            &mb,
            Some(1.308),
            NamedMutex::create(None).ok(),
        );
        let ctl = ctl.expect(&status);
        assert!(ctl.set_override(1.320).is_err());
        assert_eq!(ctl.read_state().unwrap(), RichtekState { en_vfix: true, code: 0x0D5 });
    }
}
