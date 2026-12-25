//! Intel overclocking mailbox (MSR 0x150).

use std::fmt;
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};

use super::KernelDriver;
use super::native::lock;

/// Voltage/frequency settings of one FIVR domain as reported by the OC mailbox.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VfDomainSettings {
    pub max_ratio: i32,
    /// Static override target in volts (0 = none / adaptive).
    pub target_volts: f64,
    pub override_mode: bool,
    /// Offset in volts, -1.0 .. +1.0 (11-bit signed in 1/1024 V).
    pub offset_volts: f64,
}

impl fmt::Display for VfDomainSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ratio={} mode={} target={:.3}V offset={:+.0}mV",
            self.max_ratio,
            if self.override_mode { "override" } else { "adaptive" },
            self.target_volts,
            self.offset_volts * 1000.0
        )
    }
}

/// Serialises whole transactions (and read-modify-write sequences), across every instance: MSR
/// 0x150 on any core reaches the same mailbox in the package, and the per-core ceilings make an
/// instance per core. With a lock each, the per-core dialog's writes and the window's periodic
/// domain reads interleaved, so one transaction could take the other's answer, and a
/// read-modify-write then put it back into the wrong domain. The C# lock is re-entrant; here
/// the public methods take it once and call the `*_locked` helpers.
static TRANSACTION: Mutex<()> = Mutex::new(());

/// Intel overclocking mailbox (MSR 0x150). Used for per-domain voltage offsets
/// and static overrides. Works through the CPU FIVR/SVID path, so it does
/// not depend on the motherboard VRM controller.
#[derive(Clone)]
pub struct OcMailbox {
    drv: Arc<dyn KernelDriver>,
    cpu: i32,
}

impl OcMailbox {
    pub const MSR_OC_MAILBOX: u32 = 0x150;

    pub const CMD_READ_VF: u8 = 0x10;
    pub const CMD_WRITE_VF: u8 = 0x11;
    pub const CMD_READ_ICCMAX: u8 = 0x16;
    pub const CMD_WRITE_ICCMAX: u8 = 0x17;
    /// Turbo control word; MSI Dragon Power ORs 0x14 into it on every CPU-ratio apply.
    pub const CMD_READ_MISC_TURBO: u8 = 0x18;
    pub const CMD_WRITE_MISC_TURBO: u8 = 0x19;
    /// Core ratio ceiling (low byte). Separate from MSR 0x1AD and the domain-0 VF ratio: on the
    /// Z790 MPOWER it read x54 and held the cores there with both of those at x55.
    pub const CMD_READ_CORE_RATIO_CEILING: u8 = 0x1C;
    pub const CMD_WRITE_CORE_RATIO_CEILING: u8 = 0x1D;
    /// Alder Lake / Raptor Lake (LGA1700) integrated CPU BCLK PLL target in kHz (bits 20:0).
    /// Same interface used by MSI Dragon Power's `ADLClock` on boards without an external EC clock
    /// generator (e.g. PRO Z790-P WIFI DDR4).
    pub const CMD_GET_BCLK: u8 = 0x22;
    pub const CMD_SET_BCLK: u8 = 0x23;

    // Domain indices. Read off the hardware rather than taken from the usual documentation, by
    // comparing every domain against the values the vendor tool displays on a Raptor Lake-S /
    // Z790 board: domain 4 held the BIOS "SA Voltage" (1.190 V) and domain 5 the
    // "CPU E-Core L2 Voltage" (1.050 V), both matching to the millivolt. Domain 3 is the uncore
    // and reads zero here. Published tables commonly list E-core L2 as 3, which is wrong on
    // this part - reading domain 3 gets a rail nobody set.
    /// IA cores (P-cores)
    pub const DOMAIN_CORE: i32 = 0;
    /// Graphics
    pub const DOMAIN_GT: i32 = 1;
    /// Ring / LLC (cache)
    pub const DOMAIN_RING: i32 = 2;
    /// Uncore
    pub const DOMAIN_UNCORE: i32 = 3;
    /// System agent
    pub const DOMAIN_SA: i32 = 4;
    /// E-core L2 (present even when the E-cores are disabled)
    pub const DOMAIN_ECORE: i32 = 5;

    pub fn new(drv: Arc<dyn KernelDriver>, cpu: i32) -> Self {
        Self { drv, cpu }
    }

    /// Executes one mailbox transaction. Returns the response code (0 = OK) and the data dword.
    pub fn execute(&self, command: u8, param1: u8, param2: u8, data: u32) -> Result<(u8, u32)> {
        let _g = lock(&TRANSACTION);
        self.execute_locked(command, param1, param2, data)
    }

    fn execute_locked(&self, command: u8, param1: u8, param2: u8, data: u32) -> Result<(u8, u32)> {
        if !self.wait_not_busy() {
            bail!("OC mailbox busy.");
        }
        let v: u64 = (1u64 << 63)
            | ((command as u64) << 32)
            | ((param1 as u64) << 40)
            | ((param2 as u64) << 48)
            | data as u64;
        if !self.drv.write_msr(Self::MSR_OC_MAILBOX, v, self.cpu) {
            bail!("OC mailbox write failed (MSR 0x150 not accepted; mailbox disabled or CPU not supported).");
        }
        if !self.wait_not_busy() {
            bail!("OC mailbox did not complete.");
        }
        let Some(r) = self.drv.read_msr(Self::MSR_OC_MAILBOX, self.cpu) else {
            bail!("OC mailbox response could not be read; the command is not verified.");
        };
        if (r >> 63) != 0 {
            bail!("OC mailbox response changed during the transaction; try again with other tuning tools closed.");
        }
        Ok((((r >> 32) & 0xFF) as u8, r as u32))
    }

    fn wait_not_busy(&self) -> bool {
        for _ in 0..1000 {
            let Some(v) = self.drv.read_msr(Self::MSR_OC_MAILBOX, self.cpu) else {
                return false;
            };
            if (v >> 63) == 0 {
                return true;
            }
            crate::hw::native::spin_wait(200); // Thread.SpinWait(200)
        }
        false
    }

    pub fn is_available(&self) -> bool {
        matches!(self.execute(Self::CMD_READ_VF, Self::DOMAIN_CORE as u8, 0, 0), Ok((0, _)))
    }

    /// The OC mailbox completion codes as Intel's reference firmware names them. Arrow Lake
    /// bears the table out: its missing E-core L2 domain answers 2 (invalid domain) and its GT
    /// domain, which the mailbox does not reach, answers 5 (OC not supported). The earlier table
    /// here called those "illegal data" and "voltage exceeds limit".
    pub const STATUS_BUSY: u8 = 0x08;

    pub fn describe_status(status: u8) -> String {
        match status {
            0 => "OK".into(),
            1 => "OC locked".into(),
            2 => "invalid domain".into(),
            3 => "ratio exceeds limit".into(),
            4 => "voltage exceeds limit".into(),
            5 => "overclocking not supported on this domain".into(),
            6 => "write failed".into(),
            7 => "read failed".into(),
            // Not in the reference table; read off an Arrow Lake. 0x08 comes back while the CPU is
            // still applying the previous voltage change (the same write 200 ms later is accepted)
            // and for a write of the all-zero word to a domain that already holds it.
            Self::STATUS_BUSY => "busy applying the previous change".into(),
            // Only seen with the BIOS's undervolt protection on, for any change to the core
            // domain; with it off the same write is accepted.
            0x13 => "refused by undervolt protection (turn \"Undervolt Protection\" off in the BIOS)".into(),
            _ => format!("status 0x{status:02X}"),
        }
    }

    pub fn read_domain(&self, domain: i32) -> Result<VfDomainSettings> {
        let _g = lock(&TRANSACTION);
        self.read_domain_locked(domain)
    }

    fn read_domain_locked(&self, domain: i32) -> Result<VfDomainSettings> {
        let (st, d) = self.execute_locked(Self::CMD_READ_VF, domain as u8, 0, 0)?;
        if st != 0 {
            bail!("Mailbox read of domain {domain} failed: {}.", Self::describe_status(st));
        }
        Ok(Self::decode(d))
    }

    pub fn decode(d: u32) -> VfDomainSettings {
        let mut off_raw = ((d >> 21) & 0x7FF) as i32;
        if (off_raw & 0x400) != 0 {
            off_raw -= 0x800;
        }
        VfDomainSettings {
            max_ratio: (d & 0xFF) as i32,
            target_volts: ((d >> 8) & 0xFFF) as f64 / 1024.0,
            override_mode: ((d >> 20) & 1) == 1,
            offset_volts: off_raw as f64 / 1024.0,
        }
    }

    pub fn encode(s: &VfDomainSettings) -> u32 {
        // Math.Round is round-half-to-even; (int) of a double saturates (NaN -> 0) like `as`.
        let target = ((s.target_volts * 1024.0).round_ties_even() as i32).clamp(0, 0xFFF) as u32;
        let off = ((s.offset_volts * 1024.0).round_ties_even() as i32).clamp(-1024, 1023);
        let off_raw = (off & 0x7FF) as u32;
        (s.max_ratio & 0xFF) as u32 | (target << 8) | ((if s.override_mode { 1u32 } else { 0 }) << 20) | (off_raw << 21)
    }

    pub fn write_domain(&self, domain: i32, s: &VfDomainSettings) -> Result<()> {
        let _g = lock(&TRANSACTION);
        self.write_domain_locked(domain, s)
    }

    /// One VF write, sent again while the CPU answers "busy" (0x08). Arrow Lake gives that for a
    /// while after a voltage change: putting an offset back to 0 straight after setting it was
    /// refused, and the same write 200 ms later accepted. Up to about a second.
    fn write_vf_retrying(&self, domain: i32, word: u32) -> Result<u8> {
        let mut st = Self::STATUS_BUSY;
        for attempt in 0..10 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            st = self.execute_locked(Self::CMD_WRITE_VF, domain as u8, 0, word)?.0;
            if st != Self::STATUS_BUSY {
                break;
            }
            // Writing back what the domain already holds also answers 0x08: nothing to wait for.
            if Self::encode(&self.read_domain_locked(domain)?) == word {
                return Ok(0);
            }
        }
        Ok(st)
    }

    fn write_domain_locked(&self, domain: i32, s: &VfDomainSettings) -> Result<()> {
        let before = Self::encode(&self.read_domain_locked(domain)?);
        let requested = Self::encode(s);
        let attempt = (|| -> Result<()> {
            let st = self.write_vf_retrying(domain, requested)?;
            if st != 0 {
                bail!("Mailbox write to domain {domain} rejected: {}.", Self::describe_status(st));
            }
            let actual = Self::encode(&self.read_domain_locked(domain)?);
            if actual != requested {
                bail!(
                    "Mailbox domain {domain} did not retain the request (requested 0x{requested:08X}, read back 0x{actual:08X}). BIOS restrictions or a hypervisor may be filtering writes."
                );
            }
            Ok(())
        })();
        if let Err(ex) = attempt {
            let restore = match (|| -> Result<bool> {
                let restore_status = self.write_vf_retrying(domain, before)?;
                Ok(restore_status == 0 && Self::encode(&self.read_domain_locked(domain)?) == before)
            })() {
                Ok(true) => "Previous mailbox value restored and read back.".to_string(),
                Ok(false) => "Previous mailbox value could not be verified after restore.".to_string(),
                Err(restore_error) => format!("Restore failed: {restore_error}"),
            };
            bail!("{ex} {restore}");
        }
        Ok(())
    }

    /// Sets an adaptive-mode voltage offset, keeping the domain ratio.
    ///
    /// A domain in override mode keeps its override: the .NET build (and the first Rust port)
    /// cleared override mode and the target here, so "SA offset -5 mV" on a BIOS that fixes SA at
    /// 1.189 V silently switched SA to adaptive voltage instead - and the restore to 0 left it
    /// adaptive. On the Z790 MPOWER with overclocked DDR5 that hard-froze the machine three times.
    /// So in override mode a new offset is refused (change the target instead), and 0 only clears
    /// an offset while leaving the override target alone.
    ///
    /// An adaptive target (the voltage the BIOS asks for at the turbo ratios) stays as well: it was
    /// zeroed here once, which dropped it for good, since Reset puts back only the offset.
    pub fn set_offset(&self, domain: i32, offset_volts: f64) -> Result<()> {
        self.change_offset(domain, offset_volts, false)
    }

    /// Puts the offset back that the domain had in `start`. A BIOS can set one beside a fixed voltage,
    /// so there it is no new offset and goes back in override mode too.
    pub fn restore_offset(&self, domain: i32, start: &VfDomainSettings) -> Result<()> {
        self.change_offset(domain, start.offset_volts, start.override_mode)
    }

    fn change_offset(&self, domain: i32, offset_volts: f64, beside_override: bool) -> Result<()> {
        let _g = lock(&TRANSACTION);
        let mut s = self.read_domain_locked(domain)?;
        let held = Self::encode(&s);
        s.offset_volts = offset_volts;
        // Nothing to write, even in override mode: a BIOS can set a fixed voltage and an offset.
        if Self::encode(&s) == held {
            return Ok(());
        }
        if s.override_mode && offset_volts != 0.0 && !beside_override {
            bail!(
                "Domain {domain} is held at a fixed {:.3} V, which takes no new offset. Change the voltage target instead.",
                s.target_volts
            );
        }
        self.write_domain_locked(domain, &s)
    }

    /// Sets a static override voltage (volts). 0 restores adaptive mode.
    pub fn set_override(&self, domain: i32, volts: f64) -> Result<()> {
        let _g = lock(&TRANSACTION);
        let mut s = self.read_domain_locked(domain)?;
        if volts <= 0.0 {
            s.override_mode = false;
            s.target_volts = 0.0;
        } else {
            s.override_mode = true;
            s.target_volts = volts;
        }
        self.write_domain_locked(domain, &s)
    }

    /// Puts the target and the mode back that the domain had in `start`, and leaves the offset as it is
    /// now. An adaptive domain can hold a target of its own, which `set_override(domain, 0.0)` drops.
    pub fn restore_target(&self, domain: i32, start: &VfDomainSettings) -> Result<()> {
        let _g = lock(&TRANSACTION);
        let now = self.read_domain_locked(domain)?;
        self.write_domain_locked(
            domain,
            &VfDomainSettings { target_volts: start.target_volts, override_mode: start.override_mode, ..now },
        )
    }

    /// A fixed voltage that is exactly `volts`: the domain's adaptive offset is cleared with it,
    /// where [`OcMailbox::set_override`] keeps it. For LGA2066, whose uncore arrives from the BIOS
    /// with +100 mV of offset. Undo with the word the domain started with.
    pub fn set_fixed(&self, domain: i32, volts: f64) -> Result<()> {
        let _g = lock(&TRANSACTION);
        let max_ratio = self.read_domain_locked(domain)?.max_ratio;
        self.write_domain_locked(domain, &VfDomainSettings { max_ratio, target_volts: volts, override_mode: true, offset_volts: 0.0 })
    }

    /// Current core ratio ceiling (mailbox 0x1C, low byte); `None` where the command is unsupported.
    pub fn read_core_ratio_ceiling(&self) -> Option<i32> {
        match self.execute(Self::CMD_READ_CORE_RATIO_CEILING, 0, 0, 0) {
            Ok((0, d)) => Some((d & 0xFF) as i32),
            _ => None,
        }
    }

    /// Sets the core ratio ceiling to `wanted`, the way MSI Dragon Power applies a CPU ratio:
    /// mailbox 0x1D with the ratio, then 0x14 ORed into the turbo control word (0x18 -> 0x19).
    /// Without this the cores stay at the ceiling the BIOS left, whatever MSR 0x1AD says. Returns
    /// whether anything was written. Firmware that does not implement 0x1C is left alone.
    pub fn set_core_ratio_ceiling(&self, wanted: i32) -> Result<bool> {
        // A ceiling of 0 means none is reported (or the command is a stub): leave it alone, as
        // the domain-0 ratio is when the mailbox reports 0.
        let Some(current) = self.read_core_ratio_ceiling().filter(|&c| c > 0) else { return Ok(false) };
        if current == wanted || !(1..=255).contains(&wanted) {
            return Ok(false);
        }
        let (st, _) = self.execute(Self::CMD_WRITE_CORE_RATIO_CEILING, 0, 0, wanted as u32)?;
        if st != 0 {
            bail!("Core ratio ceiling x{wanted} rejected: {}.", Self::describe_status(st));
        }
        if let Ok((0, misc)) = self.execute(Self::CMD_READ_MISC_TURBO, 0, 0, 0) {
            if misc & 0x14 != 0x14 {
                let (st, _) = self.execute(Self::CMD_WRITE_MISC_TURBO, 0, 0, misc | 0x14)?;
                if st != 0 {
                    bail!("Turbo control update rejected: {}.", Self::describe_status(st));
                }
            }
        }
        // The new ceiling shows up a little after the write is acknowledged (50 -> 55 still read
        // x50 straight away and x55 seconds later), so give the read-back up to ~0.5 s.
        let mut last = None;
        for _ in 0..25 {
            last = self.read_core_ratio_ceiling();
            if last == Some(wanted) {
                return Ok(true);
            }
            crate::hw::native::sleep_ms(20);
        }
        match last {
            Some(r) if r == wanted => Ok(true),
            other => bail!(
                "Core ratio ceiling did not read back x{wanted} (read {}).",
                other.map_or("nothing".to_string(), |r| format!("x{r}"))
            ),
        }
    }

    /// IccMax for a domain in amperes (mailbox 0x16, bits 10:0 in 1/4 A units). Ten bits top out
    /// at 255.75 A: a Core Ultra 7 270K Plus reports 0x56C, 347 A, which ten bits read as 91 A.
    pub fn read_icc_max(&self, domain: i32) -> Option<f64> {
        match self.execute(Self::CMD_READ_ICCMAX, domain as u8, 0, 0) {
            Ok((0, d)) => Some((d & 0x7FF) as f64 / 4.0),
            _ => None,
        }
    }

    /// Reads the programmed CPU BCLK target in kHz (mailbox 0x22, bits 20:0).
    pub fn read_bclk_khz(&self) -> Result<u32> {
        let (st, d) = self.execute(Self::CMD_GET_BCLK, 0, 0, 0)?;
        if st != 0 {
            bail!("OC mailbox BCLK read (0x22) failed: {}.", Self::describe_status(st));
        }
        Ok(d & 0x1F_FFFF)
    }

    /// Programs a CPU BCLK target in kHz (mailbox 0x23). Issues a 0x22 read first inside the same
    /// transaction lock, matching MSI Dragon Power's `ADLClock::SetClock`, and retries briefly if
    /// pcode answers BUSY (0x08).
    pub fn write_bclk_khz(&self, khz: u32) -> Result<()> {
        let _g = lock(&TRANSACTION);
        let word = khz & 0x1F_FFFF;
        let mut st_get = Self::STATUS_BUSY;
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            st_get = self.execute_locked(Self::CMD_GET_BCLK, 0, 0, 0)?.0;
            if st_get != Self::STATUS_BUSY {
                break;
            }
        }
        if st_get != 0 {
            bail!("OC mailbox BCLK read (0x22) failed: {}.", Self::describe_status(st_get));
        }
        let mut st = Self::STATUS_BUSY;
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            st = self.execute_locked(Self::CMD_SET_BCLK, 0, 0, word)?.0;
            if st != Self::STATUS_BUSY {
                break;
            }
        }
        if st != 0 {
            bail!("OC mailbox BCLK write ({khz} kHz) rejected: {}.", Self::describe_status(st));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hw::intel_cpu::fakes::FakeDriver;

    #[test]
    fn voltage_request_is_quantized_retained_and_verified() {
        let d = FakeDriver::new();
        let mb = OcMailbox::new(d.clone(), 0);
        mb.set_override(0, 1.3).unwrap();
        let actual = mb.read_domain(0).unwrap();
        assert!(actual.override_mode && (actual.target_volts - 1.3).abs() < 1.0 / 1024.0, "Wrong voltage readback");
    }

    #[test]
    fn status_codes_are_intels() {
        assert_eq!(OcMailbox::describe_status(2), "invalid domain");
        assert_eq!(OcMailbox::describe_status(5), "overclocking not supported on this domain");
        assert!(OcMailbox::describe_status(0x13).contains("Undervolt Protection"));
        assert!(OcMailbox::describe_status(0x08).contains("busy"));
    }

    #[test]
    fn acknowledged_but_ignored_voltage_fails_and_restores() {
        let d = FakeDriver::new();
        d.state().ignore_voltage = true;
        let mb = OcMailbox::new(d.clone(), 0);
        assert!(mb.set_override(0, 1.3).is_err());
        assert!(d.state().domains.get(&0).copied().unwrap_or(0) == 0, "Baseline changed");
    }

    #[test]
    fn mailbox_read_failure_cannot_masquerade_as_zero_success() {
        let d = FakeDriver::new();
        d.state().fail_mailbox_response = true;
        assert!(OcMailbox::new(d.clone(), 0).read_domain(0).is_err());
    }

    #[test]
    fn negative_offset_preserves_signed_hardware_encoding() {
        let mb = OcMailbox::new(FakeDriver::new(), 0);
        mb.set_offset(0, -0.05).unwrap();
        assert!((mb.read_domain(0).unwrap().offset_volts + 0.05).abs() < 1.0 / 1024.0, "Offset sign/precision");
    }

    #[test]
    fn offset_never_drops_an_override() {
        let d = FakeDriver::new();
        let mb = OcMailbox::new(d.clone(), 4);
        mb.set_override(4, 1.189).unwrap();
        let before = mb.read_domain(4).unwrap();
        assert!(mb.set_offset(4, -0.005).is_err(), "nonzero offset in override mode must be refused");
        assert_eq!(mb.read_domain(4).unwrap(), before, "refused offset changed the domain");
        mb.set_offset(4, 0.0).unwrap();
        let after = mb.read_domain(4).unwrap();
        assert!(after.override_mode && (after.target_volts - 1.189).abs() < 1.0 / 1024.0, "restoring 0 dropped the override");
    }

    #[test]
    fn an_offset_keeps_the_adaptive_target() {
        let mb = OcMailbox::new(FakeDriver::new(), 0);
        let bios = VfDomainSettings { max_ratio: 46, target_volts: 1.25, override_mode: false, offset_volts: 0.0 };
        mb.write_domain(0, &bios).unwrap();
        mb.set_offset(0, -0.05).unwrap();
        let set = mb.read_domain(0).unwrap();
        assert_eq!((set.max_ratio, set.target_volts, set.override_mode), (46, 1.25, false));
        assert!((set.offset_volts + 0.05).abs() < 1.0 / 1024.0);
        mb.set_offset(0, 0.0).unwrap();
        assert_eq!(mb.read_domain(0).unwrap(), bios);
    }

    #[test]
    fn an_offset_already_held_is_no_error_in_override_mode() {
        let d = FakeDriver::new();
        let mb = OcMailbox::new(d.clone(), 0);
        let bios = VfDomainSettings { max_ratio: 30, target_volts: 1.125, override_mode: true, offset_volts: 102.0 / 1024.0 };
        mb.write_domain(0, &bios).unwrap();
        mb.set_offset(0, bios.offset_volts).unwrap();
        assert!(mb.set_offset(0, 0.05).is_err());
        assert_eq!(mb.read_domain(0).unwrap(), bios);
    }

    #[test]
    fn a_reset_puts_the_bios_target_and_offset_back() {
        let mb = OcMailbox::new(FakeDriver::new(), 0);
        let adaptive = VfDomainSettings { max_ratio: 46, target_volts: 1.25, override_mode: false, offset_volts: -51.0 / 1024.0 };
        mb.write_domain(0, &adaptive).unwrap();
        mb.set_override(0, 1.3).unwrap();
        mb.restore_target(0, &adaptive).unwrap();
        assert_eq!(mb.read_domain(0).unwrap(), adaptive);

        let fixed = VfDomainSettings { max_ratio: 30, target_volts: 1.125, override_mode: true, offset_volts: 102.0 / 1024.0 };
        mb.write_domain(0, &fixed).unwrap();
        mb.set_offset(0, 0.0).unwrap();
        mb.restore_offset(0, &fixed).unwrap();
        assert_eq!(mb.read_domain(0).unwrap(), fixed);
        assert!(mb.restore_offset(0, &adaptive).is_err(), "an offset the BIOS had without an override");
    }

    #[test]
    fn two_instances_never_interleave_on_the_one_mailbox() {
        // One mailbox behind every core's MSR 0x150, as on the CPU: a transaction that takes
        // the other instance's answer reads domain 4's word as domain 0's.
        let d = FakeDriver::new();
        let (core, sa) = (OcMailbox::new(d.clone(), 0), OcMailbox::new(d.clone(), 1));
        core.set_override(0, 1.25).unwrap();
        sa.set_override(4, 1.10).unwrap();
        let (want_core, want_sa) = (core.read_domain(0).unwrap(), sa.read_domain(4).unwrap());
        assert_ne!(want_core, want_sa);
        std::thread::scope(|s| {
            let a =
                s.spawn(|| (0..3000).all(|_| core.read_domain(0).is_ok_and(|v| v == want_core)));
            let b = s.spawn(|| (0..3000).all(|_| sa.read_domain(4).is_ok_and(|v| v == want_sa)));
            assert!(
                a.join().unwrap() && b.join().unwrap(),
                "a transaction read the other instance's answer"
            );
        });
    }

    #[test]
    fn display_matches_dotnet_format() {
        let s = VfDomainSettings { max_ratio: 50, target_volts: 1.3, override_mode: true, offset_volts: -0.05 };
        assert_eq!(s.to_string(), "ratio=50 mode=override target=1.300V offset=-50mV");
        assert_eq!(VfDomainSettings::default().to_string(), "ratio=0 mode=adaptive target=0.000V offset=+0mV");
    }

    #[test]
    fn bclk_khz_round_trips_through_mailbox_commands_22_and_23() {
        let d = FakeDriver::new();
        let mb = OcMailbox::new(d.clone(), 0);
        assert_eq!(mb.read_bclk_khz().unwrap(), 100_000);
        mb.write_bclk_khz(101_500).unwrap();
        assert_eq!(mb.read_bclk_khz().unwrap(), 101_500);
        // Verify CMD_GET_BCLK (0x22) preceded CMD_SET_BCLK (0x23) matching ADLClock::SetClock.
        let cmds: Vec<u8> = d
            .state()
            .writes
            .iter()
            .filter(|w| w.0 == OcMailbox::MSR_OC_MAILBOX)
            .map(|w| ((w.1 >> 32) & 0xFF) as u8)
            .collect();
        assert!(cmds.windows(2).any(|w| w == [OcMailbox::CMD_GET_BCLK, OcMailbox::CMD_SET_BCLK]));
    }
}
