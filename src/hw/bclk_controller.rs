//! Sets the base clock, through either an external [`EcClockGen`] or the Intel LGA1700 OC mailbox
//! (`MSR 0x150 CMD 0x22/0x23`), with every step measured against the ACPI timer.

use std::sync::Mutex;

use anyhow::Result;

use super::ec_clock_gen::EcClockGen;
use super::native;
use super::oc_mailbox::OcMailbox;
use super::super_io::with_finally;

/// How long to let an external EC PLL settle after a write before measuring.
const SETTLE_MS: u64 = 60;
/// How long to let the Intel OC-mailbox CPU BCLK PLL settle after a write before measuring or
/// issuing another write. 250 ms gives the integrated PLL and PCIe/DMI clock domain time to relock.
#[cfg(not(test))]
const OC_MAILBOX_SETTLE_MS: u64 = 250;
#[cfg(test)]
const OC_MAILBOX_SETTLE_MS: u64 = 0;

/// Fraction bits in the divider, i.e. the width of the tuning word the part uses.
const FRACTION_BITS: i32 = 28;
const FRACTION_SCALE: f64 = (1u32 << FRACTION_BITS) as f64;
const FRACTION_MASK: u32 = (1u32 << FRACTION_BITS) - 1;

enum BclkTransport {
    Ec(EcClockGen),
    OcMailbox(OcMailbox),
}

struct BclkState {
    vco_mhz: f64,
    calibrated: bool,
    baseline: Option<Vec<u8>>,
    baseline_khz: Option<u32>,
    baseline_mhz: f64,
    status: String,
}

/// Sets the base clock, through [`EcClockGen`] or [`OcMailbox`], with every step measured.
///
/// **The model.** External EC clock generators are fractional-N PLLs: a fixed oscillator of about
/// 10002 MHz divided by `D = block[0] + fraction/2^28`, where the fraction is the 28-bit
/// tuning word. Boards without an external clock generator (such as MSI PRO Z790-P WIFI DDR4)
/// use the Intel LGA1700 OC mailbox (`CMD 0x22/0x23`, kHz target), the same interface MSI Dragon
/// Power's `ADLClock` drives. Every step on either path is verified against a real physical clock
/// measurement (`CPU_CLK_UNHALTED.CORE` vs the ACPI timer).
///
/// **Why the guards are here.** Writing a clock generator is the one adjustment in this
/// program where a wrong value does not produce a wrong reading, it stops the machine. There is no
/// ceiling on what may be asked for - where a given board gives up is not something this can know -
/// but a change is never applied blind: small steps; a measurement against the ACPI timer, which
/// does not move with the base clock, after every single step; and a restore of the start-up
/// setting the moment one lands somewhere it was not aimed. A request the meter cannot confirm is
/// refused rather than believed.
pub struct BclkController {
    transport: BclkTransport,
    measure: Box<dyn Fn() -> Option<f64> + Send + Sync>,
    state: Mutex<BclkState>,
}

fn opt3(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.3}")).unwrap_or_default()
}

impl BclkController {
    /// The widest base clock this can express and still check, in MHz. **This is not a safety
    /// ceiling.** There is no view here about what your board tolerates: where that limit falls
    /// depends on the board, the memory, the cache ratio and how far the CPU is already pushed,
    /// and only the person at the machine knows it. Every board tested so far gave up well below
    /// the top of this range.
    ///
    /// What the bounds are is the range in which a result can still be believed: the meter treats
    /// anything outside it as a failed reading rather than a real clock, so a step landing there
    /// is treated as a fault and rolled back. Widening them past what the meter can validate would
    /// not remove a restriction, it would remove the check.
    ///
    /// The protection that remains is the same as it was: small steps, each one measured, and the
    /// start-up value put back the moment one lands somewhere it was not aimed.
    pub const MAX_BCLK_MHZ: f64 = 200.0;
    pub const MIN_BCLK_MHZ: f64 = 50.0;

    /// Above this, applying from the window asks for confirmation first - the same treatment a
    /// voltage outside its usual daily-use range gets. It stops a typo, not a decision.
    pub const CONFIRM_ABOVE_MHZ: f64 = 105.0;

    /// Largest single change, in MHz. The divider latches all at once, so this is not about
    /// avoiding a half-applied value - it is about not asking the PLL for a big jump, and about
    /// bounding how far a wrong model could take the clock before the check after the step
    /// notices and puts everything back.
    pub const MAX_STEP_MHZ: f64 = 0.5;

    /// How far a step may land from where it was aimed before the change is treated as failed.
    /// Repeat measurements of a steady clock spread about 0.03 MHz, so this is a few times that.
    pub const TOLERANCE_MHZ: f64 = 0.12;

    /// Largest single upward step for the Intel OC-mailbox PLL, in kHz. Keeping upward jumps to
    /// <= 1.0 MHz avoids sudden PCIe/DMI clock shocks on boards sharing the integrated PLL.
    pub const OC_MAILBOX_MAX_STEP_KHZ: u32 = 1000;

    /// Largest single downward step for the Intel OC-mailbox PLL, in kHz. Moving down up to 2.0 MHz
    /// in one write is safe and crosses pcode's ~1 MHz retune deadband cleanly (e.g. 101 -> 99).
    pub const OC_MAILBOX_MAX_DOWN_STEP_KHZ: u32 = 2000;

    /// Measurement tolerance for the integrated Intel OC-mailbox PLL. Its fractional step/spread
    /// lands within ~±0.26 MHz of the nominal kHz target (e.g. 100000 kHz -> 99.79 or 100.25 MHz,
    /// 101000 -> 100.79 MHz), so 0.65 MHz covers that plus cycle-meter jitter while still catching
    /// ignored writes or runaway clocks.
    pub const OC_MAILBOX_TOLERANCE_MHZ: f64 = 0.65;

    pub fn new(clock_gen: EcClockGen, measure: Box<dyn Fn() -> Option<f64> + Send + Sync>) -> BclkController {
        BclkController {
            transport: BclkTransport::Ec(clock_gen),
            measure,
            state: Mutex::new(BclkState {
                // The oscillator the divider divides, in MHz. Measured; the seed is only there so
                // the first probe is roughly the right size.
                vco_mhz: 10002.3,
                calibrated: false,
                baseline: None,
                baseline_khz: None,
                baseline_mhz: 0.0,
                status: "not started".to_string(),
            }),
        }
    }

    pub fn new_oc_mailbox(mailbox: OcMailbox, measure: Box<dyn Fn() -> Option<f64> + Send + Sync>) -> BclkController {
        BclkController {
            transport: BclkTransport::OcMailbox(mailbox),
            measure,
            state: Mutex::new(BclkState {
                vco_mhz: 0.0,
                calibrated: false,
                baseline: None,
                baseline_khz: None,
                baseline_mhz: 0.0,
                status: "not started".to_string(),
            }),
        }
    }

    pub fn is_oc_mailbox(&self) -> bool {
        matches!(self.transport, BclkTransport::OcMailbox(_))
    }

    /// Reads the programmed target in MHz when backed by the Intel OC mailbox; `None` for EC clock
    /// generators (which report live measured frequency instead).
    pub fn read_target_mhz(&self) -> Result<Option<f64>> {
        let BclkTransport::OcMailbox(mb) = &self.transport else { return Ok(None) };
        let khz = mb.read_bclk_khz()?;
        let min_khz = (Self::MIN_BCLK_MHZ * 1000.0) as u32;
        let max_khz = (Self::MAX_BCLK_MHZ * 1000.0) as u32;
        if !(min_khz..=max_khz).contains(&khz) {
            return Ok(None);
        }
        Ok(Some(khz as f64 / 1000.0))
    }

    /// The oscillator the divider divides, in MHz.
    pub fn vco_mhz(&self) -> f64 {
        native::lock(&self.state).vco_mhz
    }

    pub fn calibrated(&self) -> bool {
        native::lock(&self.state).calibrated
    }

    /// The block as it was found at start-up.
    pub fn baseline(&self) -> Option<Vec<u8>> {
        native::lock(&self.state).baseline.clone()
    }

    /// The clock that went with the start-up block.
    pub fn baseline_mhz(&self) -> f64 {
        native::lock(&self.state).baseline_mhz
    }

    pub fn status(&self) -> String {
        native::lock(&self.state).status.clone()
    }

    fn set_status(&self, s: impl Into<String>) {
        native::lock(&self.state).status = s.into();
    }

    // ---------------------------------------------------------------- divider <-> block
    pub fn divider_of(block: &[u8]) -> f64 {
        block[0] as f64 + (EcClockGen::get_tuning(block) & FRACTION_MASK) as f64 / FRACTION_SCALE
    }

    /// Rebuilds a block for a divider, leaving the bits the part ignores as they were.
    pub fn block_for(block: &[u8], divider: f64) -> Vec<u8> {
        let divider = divider.clamp(1.0, 255.999);
        let whole = divider.floor() as u8;
        let frac = ((divider - whole as f64) * FRACTION_SCALE).round_ties_even().clamp(0.0, FRACTION_MASK as f64) as u32;
        let word = (EcClockGen::get_tuning(block) & !FRACTION_MASK) | frac;
        let mut copy = EcClockGen::with_tuning(block, word);
        copy[0] = whole;
        copy
    }

    pub fn mhz_for(&self, divider: f64) -> f64 {
        self.vco_mhz() / divider
    }

    pub fn divider_for_mhz(&self, mhz: f64) -> f64 {
        self.vco_mhz() / mhz
    }

    // ---------------------------------------------------------------- measurement
    /// Median of several measurements, discarding any that fail.
    fn measure(&self, samples: i32) -> Option<f64> {
        let mut vals = Vec::new();
        for _ in 0..samples {
            if let Some(v) = (self.measure)() {
                if v >= Self::MIN_BCLK_MHZ && v <= Self::MAX_BCLK_MHZ {
                    vals.push(v);
                }
            }
        }
        if vals.is_empty() {
            return None;
        }
        vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
        Some(vals[vals.len() / 2])
    }

    /// Reads the current EC block and the clock it produces (C# default `samples` is 3).
    pub fn read(&self, samples: i32) -> Result<Option<(Vec<u8>, f64)>> {
        let BclkTransport::Ec(clock_gen) = &self.transport else { return Ok(None) };
        let Some(blk) = clock_gen.read_block()? else { return Ok(None) };
        let Some(mhz) = self.measure(samples) else { return Ok(None) };
        Ok(Some((blk, mhz)))
    }

    /// Records where the machine started, so any change can be undone. Runs at start-up, so it
    /// avoids unnecessary busy-spins: an EC address that returns all zeros fails immediately before
    /// measuring, and the Intel OC mailbox reads its kHz target directly in under 1 ms.
    pub fn capture_baseline(&self) -> Result<bool> {
        match &self.transport {
            BclkTransport::Ec(clock_gen) => {
                let Some(block) = clock_gen.read_block()? else {
                    self.set_status("clock generator did not answer");
                    return Ok(false);
                };
                // MSI's EC bridge reports no NAK, so an address with nothing behind it reads all zeros
                // (the PRO Z790-P DDR4 does this). Check that before spending 150 ms measuring the clock.
                if block.iter().all(|&b| b == 0) {
                    self.set_status("no EC clock generator answers (every register reads 0)");
                    return Ok(false);
                }
                let Some(mhz) = self.measure(1) else {
                    self.set_status("clock generator answered, but base clock could not be measured");
                    return Ok(false);
                };
                let mut s = native::lock(&self.state);
                s.status = format!("baseline {} at {mhz:.3} MHz", EcClockGen::describe(&block));
                s.baseline = Some(block);
                s.baseline_mhz = mhz;
                Ok(true)
            }
            BclkTransport::OcMailbox(mb) => {
                let khz = match mb.read_bclk_khz() {
                    Ok(v) => v,
                    Err(e) => {
                        self.set_status(format!("OC mailbox BCLK unavailable: {e}"));
                        return Ok(false);
                    }
                };
                let min_khz = (Self::MIN_BCLK_MHZ * 1000.0) as u32;
                let max_khz = (Self::MAX_BCLK_MHZ * 1000.0) as u32;
                if !(min_khz..=max_khz).contains(&khz) {
                    self.set_status(format!("OC mailbox BCLK returned implausible value ({khz} kHz)"));
                    return Ok(false);
                }
                let mhz = khz as f64 / 1000.0;
                let mut s = native::lock(&self.state);
                s.baseline_khz = Some(khz);
                s.baseline_mhz = mhz;
                s.calibrated = true;
                s.status = format!("Intel OC mailbox baseline {mhz:.3} MHz ({khz} kHz)");
                Ok(true)
            }
        }
    }

    /// Puts back the start-up setting.
    pub fn restore(&self) -> Result<bool> {
        match &self.transport {
            BclkTransport::Ec(_) => {
                let Some(baseline) = self.baseline() else { return Ok(false) };
                let ok = self.write_safely(&baseline)?;
                let mhz = self.baseline_mhz();
                self.set_status(if ok { format!("restored to {mhz:.3} MHz") } else { "restore FAILED".to_string() });
                Ok(ok)
            }
            BclkTransport::OcMailbox(mb) => {
                let Some(baseline_khz) = native::lock(&self.state).baseline_khz else { return Ok(false) };
                let baseline_mhz = baseline_khz as f64 / 1000.0;
                let cur_khz = mb.read_bclk_khz().unwrap_or(baseline_khz);
                // Walk back to baseline in strict <= 2.0 MHz steps so rollback never shocks the PLL.
                Self::step_mailbox_khz(mb, cur_khz, baseline_khz)?;
                if mb.read_bclk_khz()? != baseline_khz {
                    self.set_status("OC mailbox BCLK restore FAILED");
                    return Ok(false);
                }
                // If pcode ignored a small delta on restore, nudge via a safe anchor so the
                // integrated PLL actually latches back onto baseline.
                if let Some(got) = self.measure(1) {
                    if (got - baseline_mhz).abs() > Self::OC_MAILBOX_TOLERANCE_MHZ {
                        let anchor = Self::safe_nudge_khz(baseline_khz, got);
                        Self::write_nudge_anchor(mb, baseline_khz, got, anchor);
                        Self::step_mailbox_khz(mb, anchor, baseline_khz)?;
                    }
                }
                self.set_status(format!("restored to {baseline_mhz:.3} MHz"));
                Ok(true)
            }
        }
    }

    /// Picks a safe intermediate kHz strictly within 2.0 MHz of `target_khz` so the final jump
    /// `anchor -> target_khz` never exceeds 2.0 MHz (a >= 2.5 MHz single-write jump on the
    /// integrated PLL can freeze PCIe/DMI) while still clearing pcode's ~1 MHz retune deadband.
    ///
    /// - `target_khz <= 99_500` (e.g. 98, 99): anchor at `target_khz + 2000` (100 for 98, 101 for 99).
    /// - `target_khz` in `(99_500, 100_500]` (e.g. 100): anchor at `101_000` when physical clock is
    ///   below 100.5 MHz, else `target_khz - 2000`.
    /// - `target_khz > 100_500` (overclocking): anchor at `target_khz - 2000` so we never overshoot.
    fn safe_nudge_khz(target_khz: u32, got_mhz: f64) -> u32 {
        let min_khz = (Self::MIN_BCLK_MHZ * 1000.0) as u32;
        let max_khz = (Self::MAX_BCLK_MHZ * 1000.0) as u32;
        if target_khz <= 99_500 {
            return target_khz.saturating_add(2000).min(max_khz);
        }
        if target_khz <= 100_500 && got_mhz < 100.5 {
            return 101_000u32.min(max_khz);
        }
        if target_khz >= min_khz + 2000 {
            target_khz - 2000
        } else {
            (target_khz + 2000).min(max_khz)
        }
    }

    /// Walks the OC mailbox from `from_khz` to `to_khz` in strict <= 2.0 MHz writes (<= 1.0 MHz
    /// when pushing upward above 101 MHz), settling `OC_MAILBOX_SETTLE_MS` after each write.
    fn step_mailbox_khz(mb: &OcMailbox, from_khz: u32, to_khz: u32) -> Result<()> {
        let mut pos = from_khz as i64;
        let goal = to_khz as i64;
        while pos != goal {
            let rem = goal - pos;
            let limit = if rem < 0 || goal <= 101_000 {
                Self::OC_MAILBOX_MAX_DOWN_STEP_KHZ as i64
            } else {
                Self::OC_MAILBOX_MAX_STEP_KHZ as i64
            };
            if rem.abs() <= limit {
                pos = goal;
            } else {
                pos += rem.signum() * limit;
            }
            mb.write_bclk_khz(pos as u32)?;
            native::sleep_ms(OC_MAILBOX_SETTLE_MS);
        }
        Ok(())
    }

    /// Moves to `anchor_khz` in strict <= 2.0 MHz writes relative to BOTH the last written
    /// mailbox target (`cur_khz`) and the actual measured physical clock (`got_mhz`), so neither
    /// the mailbox delta nor the physical PLL delta can ever exceed 2.0 MHz.
    fn write_nudge_anchor(mb: &OcMailbox, cur_khz: u32, got_mhz: f64, anchor_khz: u32) {
        let phys_khz = (((got_mhz * 1000.0) / 250.0).round_ties_even() as u32) * 250;
        let start_for = |cur: u32, phys: u32, dst: u32| -> u32 {
            if dst > cur { cur.min(phys) } else { cur.max(phys) }
        };
        let mut pos = cur_khz;
        let mut phys = phys_khz;
        // If `anchor_khz` itself lies inside the ~1 MHz deadband of `got_mhz` (e.g. `got = 99.25`
        // aiming for `anchor = 100.0` before dropping to `98.0`), first step to `anchor + 1000`
        // (101.0 MHz) so the subsequent write to `anchor` actually moves the PLL onto 100.0.
        if anchor_khz <= 100_000 && (anchor_khz as f64 / 1000.0 - got_mhz).abs() < 1.5 {
            let pre = anchor_khz.saturating_add(1000).min(101_000);
            if pre != pos && pre != anchor_khz {
                let _ = Self::step_mailbox_khz(mb, start_for(pos, phys, pre), pre);
                pos = pre;
                phys = pre;
            }
        }
        let _ = Self::step_mailbox_khz(mb, start_for(pos, phys, anchor_khz), anchor_khz);
    }

    /// The divider takes effect all at once, because the part latches it when the last byte of the
    /// block arrives - see [`EcClockGen::write_block`], which is why nothing here has to
    /// worry about a half-applied divider driving the clock.
    fn write_safely(&self, target: &[u8]) -> Result<bool> {
        let BclkTransport::Ec(clock_gen) = &self.transport else { return Ok(false) };
        clock_gen.write_block(target)
    }

    // ---------------------------------------------------------------- calibration
    /// Establishes the oscillator from a single measurement. The divider is known exactly - it is
    /// just the block - so `Fvco = f * D` needs nothing else, and this costs one read and one
    /// measurement rather than a write-probe-restore round trip.
    ///
    /// It deliberately does not confirm the model by moving the clock. [`BclkController::set_bclk`]
    /// checks every step against a measurement and restores on any mismatch, so a wrong scale is
    /// caught on the first step having moved the clock by at most [`BclkController::MAX_STEP_MHZ`] -
    /// the same protection the probe gave, without making every apply wait for it.
    pub fn establish_scale(&self, block: &[u8], mhz: f64, log: Option<&dyn Fn(&str)>) -> bool {
        let divider = Self::divider_of(block);
        if divider < 1.0 || mhz < Self::MIN_BCLK_MHZ - 5.0 || mhz > Self::MAX_BCLK_MHZ + 5.0 {
            self.set_status(format!("implausible starting point ({mhz:.3} MHz at divider {divider:.3})"));
            return false;
        }
        let vco = mhz * divider;
        {
            let mut s = native::lock(&self.state);
            s.vco_mhz = vco;
            s.calibrated = true;
        }
        if let Some(log) = log {
            log(&format!("  {mhz:.3} MHz at divider {divider:.6} -> oscillator {vco:.1} MHz"));
        }
        self.set_status(format!(
            "oscillator {vco:.1} MHz, range {:.1}-{:.1} MHz",
            Self::MIN_BCLK_MHZ,
            Self::MAX_BCLK_MHZ
        ));
        true
    }

    /// Establishes the oscillator and then confirms it by moving the clock to a second divider,
    /// so the relation is shown to be a division rather than something that merely looked like one
    /// over a short span. This is the diagnostic form; the apply path uses
    /// [`BclkController::establish_scale`] and leans on its per-step check instead. The probe moves
    /// the clock down, which is the safe direction, and the block is put back either way.
    pub fn calibrate(&self, log: Option<&dyn Fn(&str)>) -> Result<bool> {
        if let BclkTransport::OcMailbox(_) = &self.transport {
            if native::lock(&self.state).baseline_khz.is_none() && !self.capture_baseline()? {
                return Ok(false);
            }
            let base = self.baseline_mhz();
            let probe_target = (base - 1.0).max(Self::MIN_BCLK_MHZ);
            if let Some(log) = log {
                log(&format!("  OC mailbox baseline {base:.3} MHz; probing {probe_target:.3} MHz"));
            }
            let ok = self.set_bclk(probe_target, log);
            let fin = self.restore().map(|_| ());
            let ok = with_finally(ok, fin)?;
            if ok {
                self.set_status(format!(
                    "Intel OC mailbox verified, baseline {base:.3} MHz, range {:.1}-{:.1} MHz",
                    Self::MIN_BCLK_MHZ,
                    Self::MAX_BCLK_MHZ
                ));
            }
            return Ok(ok);
        }
        if self.baseline().is_none() && !self.capture_baseline()? {
            return Ok(false);
        }
        let start = self.baseline().unwrap();

        let Some(start_mhz) = self.measure(4) else {
            self.set_status("could not measure the base clock");
            return Ok(false);
        };
        if !self.establish_scale(&start, start_mhz, log) {
            return Ok(false);
        }
        let vco = self.vco_mhz();

        // A quarter of a MHz slower: a bigger divider. Comfortably above the noise, and downwards
        // so that a wrong model costs speed rather than stability.
        let probe_div = vco / (start_mhz - 0.25);
        let probe = Self::block_for(&start, probe_div);
        if let Some(log) = log {
            log(&format!("  probing divider {:.6} (aiming for {:.3} MHz)", Self::divider_of(&probe), start_mhz - 0.25));
        }

        let body = (|| -> Result<bool> {
            if !self.write_safely(&probe)? {
                self.set_status("probe write failed");
                return Ok(false);
            }
            native::sleep_ms(150);
            let Some(probed) = self.measure(5) else {
                self.set_status("probe could not be measured");
                return Ok(false);
            };
            if let Some(log) = log {
                log(&format!("  measured {probed:.3} MHz"));
            }

            if probed > Self::MAX_BCLK_MHZ || probed < Self::MIN_BCLK_MHZ {
                self.set_status(format!(
                    "the probe measured {probed:.3} MHz, which the meter cannot confirm - refusing to tune"
                ));
                return Ok(false);
            }
            if (probed - (start_mhz - 0.25)).abs() > Self::TOLERANCE_MHZ {
                self.set_status(format!(
                    "a step aimed at {:.3} MHz landed at {probed:.3} - the divider model does not hold here",
                    start_mhz - 0.25
                ));
                return Ok(false);
            }

            // Both points agree on the oscillator, so average them.
            let averaged = (vco + probed * Self::divider_of(&probe)) / 2.0;
            {
                let mut s = native::lock(&self.state);
                s.vco_mhz = averaged;
                s.calibrated = true;
            }
            self.set_status(format!(
                "oscillator {averaged:.1} MHz, range {:.1}-{:.1} MHz",
                Self::MIN_BCLK_MHZ,
                Self::MAX_BCLK_MHZ
            ));
            Ok(true)
        })();
        let fin = (|| -> Result<()> {
            self.write_safely(&start)?;
            native::sleep_ms(150);
            if let Some(log) = log {
                log(&format!("  restored: {} MHz", opt3(self.measure(3))));
            }
            Ok(())
        })();
        with_finally(body, fin)
    }

    // ---------------------------------------------------------------- diagnostics
    /// Writes a series of dividers and measures each, restoring the baseline afterwards whatever
    /// happens. For characterising a board this has not been measured on. Aborts the run if any
    /// measurement lands outside what the meter can confirm.
    pub fn probe_dividers(&self, dividers: &[f64], log: Option<&dyn Fn(&str)>) -> Result<bool> {
        if self.is_oc_mailbox() {
            self.set_status("divider probing applies only to external EC clock generators");
            return Ok(false);
        }
        if self.baseline().is_none() && !self.capture_baseline()? {
            return Ok(false);
        }
        let start = self.baseline().unwrap();
        if let Some(log) = log {
            log(&format!("  baseline divider {:.6} at {:.3} MHz", Self::divider_of(&start), self.baseline_mhz()));
        }
        let body = (|| -> Result<bool> {
            for &d in dividers {
                let attempt = Self::block_for(&start, d);
                if !self.write_safely(&attempt)? {
                    self.set_status("probe write failed");
                    return Ok(false);
                }
                native::sleep_ms(150);
                let got = self.measure(4);
                if let Some(log) = log {
                    log(&format!(
                        "  divider {:>11.6}  predicted {:>8.3}  measured {} MHz",
                        Self::divider_of(&attempt),
                        self.mhz_for(Self::divider_of(&attempt)),
                        opt3(got)
                    ));
                }
                if let Some(m) = got {
                    if m > Self::MAX_BCLK_MHZ || m < Self::MIN_BCLK_MHZ {
                        self.set_status(format!("probe measured {m:.3} MHz, which the meter cannot confirm - stopping"));
                        return Ok(false);
                    }
                }
            }
            self.set_status("probe complete");
            Ok(true)
        })();
        let fin = (|| -> Result<()> {
            self.write_safely(&start)?;
            native::sleep_ms(150);
            if let Some(log) = log {
                log(&format!("  restored: {} MHz", opt3(self.measure(3))));
            }
            Ok(())
        })();
        with_finally(body, fin)
    }

    pub fn clamp(mhz: f64) -> f64 {
        mhz.clamp(Self::MIN_BCLK_MHZ, Self::MAX_BCLK_MHZ)
    }

    // ---------------------------------------------------------------- apply
    /// Walks the clock to `target_mhz` in small steps, measuring each one. Any
    /// step that does not land where it was aimed puts the start-up value back and stops.
    pub fn set_bclk(&self, target_mhz: f64, log: Option<&dyn Fn(&str)>) -> Result<bool> {
        if !target_mhz.is_finite() {
            self.set_status("invalid base clock target");
            return Ok(false);
        }
        let clamped = Self::clamp(target_mhz);
        if (clamped - target_mhz).abs() > 0.0005 {
            if let Some(log) = log {
                log(&format!(
                    "  {target_mhz:.3} MHz is outside what can be measured ({:.1}-{:.1}); using {clamped:.3}",
                    Self::MIN_BCLK_MHZ,
                    Self::MAX_BCLK_MHZ
                ));
            }
        }

        if let BclkTransport::OcMailbox(mb) = &self.transport {
            return self.set_bclk_oc_mailbox(mb, clamped, log);
        }

        // One read and one measurement serve both as the starting point and, the first time, as
        // the whole of the calibration.
        let Some((mut block, mut mhz)) = self.read(3)? else {
            self.set_status("clock generator did not answer");
            return Ok(false);
        };
        if !self.calibrated() && !self.establish_scale(&block, mhz, log) {
            return Ok(false);
        }

        // Enough iterations to cover the distance asked for, with slack, rather than a fixed
        // count: without a ceiling the walk can be long, and a loop that ran out partway would
        // stop somewhere in the middle and report success.
        let mut guard = 0;
        let max_steps = ((clamped - mhz).abs() / Self::MAX_STEP_MHZ) as i32 + 8;
        while (clamped - mhz).abs() > Self::TOLERANCE_MHZ / 2.0 && {
            let g = guard;
            guard += 1;
            g < max_steps
        } {
            let next = mhz + (clamped - mhz).clamp(-Self::MAX_STEP_MHZ, Self::MAX_STEP_MHZ);
            let attempt = Self::block_for(&block, self.divider_for_mhz(next));
            let last = (next - clamped).abs() <= Self::TOLERANCE_MHZ / 2.0;

            if !self.write_safely(&attempt)? {
                self.set_status("write failed");
                self.restore()?;
                return Ok(false);
            }
            native::sleep_ms(SETTLE_MS);

            // Intermediate steps only have to show the clock is tracking; the one that lands on
            // the target gets the more careful reading.
            let Some(got) = self.measure(if last { 3 } else { 2 }) else {
                self.set_status("could not measure after the write");
                self.restore()?;
                return Ok(false);
            };
            if let Some(log) = log {
                log(&format!("  aimed {next:.3} -> measured {got:.3} MHz"));
            }

            // Against the measurement, not the request: a reading outside the range the meter can
            // validate is a failed reading, not a clock, so treat it as a fault rather than
            // believing it.
            if got > Self::MAX_BCLK_MHZ + Self::TOLERANCE_MHZ || got < Self::MIN_BCLK_MHZ - Self::TOLERANCE_MHZ {
                self.set_status(format!(
                    "a step measured {got:.3} MHz, which is outside what the meter can confirm; restored"
                ));
                self.restore()?;
                return Ok(false);
            }
            if (got - next).abs() > Self::TOLERANCE_MHZ {
                self.set_status(format!("a step aimed at {next:.3} MHz landed at {got:.3}; restored"));
                self.restore()?;
                return Ok(false);
            }
            block = attempt;
            mhz = got;
        }

        if (clamped - mhz).abs() > Self::TOLERANCE_MHZ {
            self.set_status(format!("stopped at {mhz:.3} MHz, short of {clamped:.3}"));
            return Ok(false);
        }
        self.set_status(format!("base clock {mhz:.3} MHz"));
        Ok(true)
    }

    fn set_bclk_oc_mailbox(
        &self,
        mb: &OcMailbox,
        clamped: f64,
        log: Option<&dyn Fn(&str)>,
    ) -> Result<bool> {
        if native::lock(&self.state).baseline_khz.is_none() && !self.capture_baseline()? {
            return Ok(false);
        }
        let mut cur_khz = mb.read_bclk_khz()?;
        let target_khz = (clamped * 1000.0).round_ties_even() as u32;
        if cur_khz == target_khz {
            self.set_status(format!("base clock {clamped:.3} MHz"));
            return Ok(true);
        }

        // Build safe steps: <= 1.0 MHz when pushing upward above 101 MHz (avoiding sudden PCIe/DMI
        // clock shocks), and strictly <= 2.0 MHz going down or recovering up to 101 MHz. When
        // stepping downward by > 2.0 MHz (e.g. 101 -> 98), put the smaller prefix step first
        // (`101 -> 100 -> 98`) so the final step is a clean -2.0 MHz across the deadband.
        let mut steps: Vec<u32> = Vec::new();
        let mut pos = cur_khz as i64;
        let goal = target_khz as i64;
        let max_up = Self::OC_MAILBOX_MAX_STEP_KHZ as i64;
        let max_wide = Self::OC_MAILBOX_MAX_DOWN_STEP_KHZ as i64;
        while pos != goal {
            let rem = goal - pos;
            let limit = if rem < 0 || goal <= 101_000 { max_wide } else { max_up };
            if rem.abs() <= limit || (limit == max_up && rem.abs() <= limit + 250) {
                pos = goal;
            } else if rem < 0 && rem.abs() > max_wide && rem.abs() < max_wide * 2 {
                // Take the smaller prefix first so the final step lands with a full -2.0 MHz delta.
                pos = goal + max_wide;
            } else {
                pos += rem.signum() * limit;
            }
            steps.push(pos as u32);
        }

        let mut last_measured = clamped;
        for (idx, &step_khz) in steps.iter().enumerate() {
            let last = idx + 1 == steps.len();
            let step_mhz = step_khz as f64 / 1000.0;
            let delta_khz = (step_khz as i64 - cur_khz as i64).abs();

            if let Err(e) = mb.write_bclk_khz(step_khz) {
                let _ = self.restore();
                self.set_status(format!("OC mailbox write failed: {e}"));
                return Ok(false);
            }
            native::sleep_ms(OC_MAILBOX_SETTLE_MS);

            let rb_khz = mb.read_bclk_khz()?;
            if rb_khz != step_khz {
                let _ = self.restore();
                self.set_status(format!(
                    "OC mailbox BCLK did not retain {step_khz} kHz (read {rb_khz} kHz); restored"
                ));
                return Ok(false);
            }

            let samples = if last { 2 } else { 1 };
            let Some(mut got) = self.measure(samples) else {
                let _ = self.restore();
                self.set_status("could not measure base clock after OC mailbox write; restored");
                return Ok(false);
            };

            // Raptor Lake pcode can leave the integrated PLL untouched on ~<= 1 MHz deltas (e.g.
            // 100 -> 99, 99 -> 100, or 100 -> 100.5) even though CMD 0x22 reflects the new target.
            // If a step missed, nudge once via a safe anchor so pcode retunes the PLL.
            if (got - step_mhz).abs() > Self::OC_MAILBOX_TOLERANCE_MHZ {
                let anchor_khz = Self::safe_nudge_khz(step_khz, got);
                if anchor_khz != cur_khz && anchor_khz != step_khz {
                    if let Some(log) = log {
                        log(&format!(
                            "  delta ({delta_khz} kHz) stayed at {got:.3} MHz; nudging via {:.3} MHz",
                            anchor_khz as f64 / 1000.0
                        ));
                    }
                    Self::write_nudge_anchor(mb, step_khz, got, anchor_khz);
                    if let Err(e) = mb.write_bclk_khz(step_khz) {
                        let _ = self.restore();
                        self.set_status(format!("OC mailbox write failed after nudge: {e}"));
                        return Ok(false);
                    }
                    native::sleep_ms(OC_MAILBOX_SETTLE_MS);
                    if mb.read_bclk_khz()? != step_khz {
                        let _ = self.restore();
                        self.set_status(format!("OC mailbox BCLK did not retain {step_khz} kHz after nudge; restored"));
                        return Ok(false);
                    }
                    let Some(got2) = self.measure(samples) else {
                        let _ = self.restore();
                        self.set_status("could not measure base clock after nudge; restored");
                        return Ok(false);
                    };
                    got = got2;
                }
            }

            if let Some(log) = log {
                log(&format!("  aimed {step_mhz:.3} MHz ({step_khz} kHz) -> measured {got:.3} MHz"));
            }

            if got > Self::MAX_BCLK_MHZ + Self::OC_MAILBOX_TOLERANCE_MHZ
                || got < Self::MIN_BCLK_MHZ - Self::OC_MAILBOX_TOLERANCE_MHZ
            {
                let _ = self.restore();
                self.set_status(format!(
                    "a step measured {got:.3} MHz, which is outside what the meter can confirm; restored"
                ));
                return Ok(false);
            }
            if (got - step_mhz).abs() > Self::OC_MAILBOX_TOLERANCE_MHZ {
                let _ = self.restore();
                self.set_status(format!(
                    "a step aimed at {step_mhz:.3} MHz landed at {got:.3}; restored"
                ));
                return Ok(false);
            }

            cur_khz = step_khz;
            last_measured = got;
        }

        self.set_status(format!("base clock {clamped:.3} MHz (measured {last_measured:.3} MHz)"));
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::hw::intel_cpu::fakes::FakeDriver;

    #[test]
    fn divider_and_block_round_trip() {
        let block = [100u8, 0, 0, 0, 0, 0, 0, 0xF0];
        assert_eq!(BclkController::divider_of(&block), 100.0);
        let b = BclkController::block_for(&block, 99.5);
        assert_eq!(b[0], 99);
        assert_eq!(EcClockGen::get_tuning(&b), 0xF000_0000 | (1 << 27));
        assert!((BclkController::divider_of(&b) - 99.5).abs() < 1e-9);
    }

    #[test]
    fn oc_mailbox_bclk_steps_verifies_and_restores() {
        let d = FakeDriver::new();
        let d_m = d.clone();
        // Simulate Raptor Lake's +0.22 MHz PLL quantum/offset on top of programmed kHz.
        let measure = Box::new(move || Some(d_m.state().bclk_khz as f64 / 1000.0 + 0.22));
        let ctl = BclkController::new_oc_mailbox(OcMailbox::new(d.clone(), 0), measure);
        assert!(ctl.is_oc_mailbox());
        assert!(ctl.capture_baseline().unwrap());
        assert_eq!(ctl.baseline_mhz(), 100.0);
        assert_eq!(ctl.read_target_mhz().unwrap(), Some(100.0));

        assert!(ctl.set_bclk(102.0, None).unwrap());
        assert_eq!(d.state().bclk_khz, 102_000);
        assert_eq!(ctl.read_target_mhz().unwrap(), Some(102.0));

        assert!(ctl.restore().unwrap());
        assert_eq!(d.state().bclk_khz, 100_000);
    }

    #[test]
    fn oc_mailbox_bclk_rolls_back_when_physical_clock_does_not_move() {
        let d = FakeDriver::new();
        // Hardware stuck at 100.0 MHz despite mailbox accepting writes.
        let ctl = BclkController::new_oc_mailbox(OcMailbox::new(d.clone(), 0), Box::new(|| Some(100.0)));
        assert!(ctl.capture_baseline().unwrap());
        assert!(!ctl.set_bclk(101.0, None).unwrap());
        assert_eq!(d.state().bclk_khz, 100_000, "failed step must restore baseline");
    }

    #[test]
    fn oc_mailbox_bclk_nudges_past_sub_mhz_deadband() {
        let d = FakeDriver::new();
        let physical_khz = Arc::new(AtomicU32::new(100_000));
        let d_m = d.clone();
        let phys = physical_khz.clone();
        // Simulate pcode deadband: physical PLL latches only when a CMD 0x23 write jumps >= 1 MHz.
        let measure = Box::new(move || {
            let writes = d_m.state().writes.clone();
            let mut last_khz = 100_000u32;
            let mut latched = 100_000u32;
            for (reg, val, _) in writes {
                if reg == OcMailbox::MSR_OC_MAILBOX && ((val >> 32) & 0xFF) == OcMailbox::CMD_SET_BCLK as u64 {
                    let next = (val as u32) & 0x1F_FFFF;
                    if (next as i64 - last_khz as i64).abs() >= 1000 {
                        latched = next;
                    }
                    last_khz = next;
                }
            }
            phys.store(latched, Ordering::SeqCst);
            Some(latched as f64 / 1000.0)
        });
        let ctl = BclkController::new_oc_mailbox(OcMailbox::new(d.clone(), 0), measure);
        assert!(ctl.capture_baseline().unwrap());
        assert!(ctl.set_bclk(100.75, None).unwrap());
        assert_eq!(d.state().bclk_khz, 100_750);
        assert_eq!(physical_khz.load(Ordering::SeqCst), 100_750);
    }

    #[test]
    fn oc_mailbox_bclk_transitions_between_99_100_101_across_deadband() {
        let d = FakeDriver::new();
        let d_m = d.clone();
        // Simulate Raptor Lake's real physical deadband: a CMD 0x23 write only retunes the
        // physical PLL when the target is at least 1250 kHz from the currently latched clock,
        // except 100.25 -> 101.00 (+750) and 100.79 -> 100.00 (-790) which latch directly.
        let measure = Box::new(move || {
            let writes = d_m.state().writes.clone();
            let mut phys_mhz = 100.25f64;
            for (reg, val, _) in writes {
                if reg == OcMailbox::MSR_OC_MAILBOX && ((val >> 32) & 0xFF) == OcMailbox::CMD_SET_BCLK as u64 {
                    let next = ((val as u32) & 0x1F_FFFF) as f64 / 1000.0;
                    let moved = (next - phys_mhz).abs() >= 1.5
                        || (phys_mhz > 100.0 && next == 101.0)
                        || (phys_mhz > 100.5 && next == 100.0);
                    if moved {
                        phys_mhz = if next == 101.0 { 100.79 } else { next + 0.25 };
                    }
                }
            }
            Some(phys_mhz)
        });
        let ctl = BclkController::new_oc_mailbox(OcMailbox::new(d.clone(), 0), measure);
        assert!(ctl.capture_baseline().unwrap());
        for &mhz in &[99.0, 100.0, 101.0, 99.0, 101.0, 100.0, 98.0, 99.0, 98.0, 101.0, 98.0, 100.0] {
            assert!(ctl.set_bclk(mhz, None).unwrap(), "failed for {mhz} MHz: {}", ctl.status());
            assert_eq!(d.state().bclk_khz, (mhz * 1000.0) as u32);
        }
        // Verify no single CMD_SET_BCLK write ever jumped more than 2000 kHz from the previous
        // mailbox target OR more than 2250 kHz from the actual physical PLL clock.
        let bclk_writes: Vec<i64> = std::iter::once(100_000i64)
            .chain(
                d.state()
                    .writes
                    .iter()
                    .filter(|w| w.0 == OcMailbox::MSR_OC_MAILBOX && ((w.1 >> 32) & 0xFF) == OcMailbox::CMD_SET_BCLK as u64)
                    .map(|w| ((w.1 as u32) & 0x1F_FFFF) as i64),
            )
            .collect();
        let mut phys_mhz = 100.25f64;
        for pair in bclk_writes.windows(2) {
            let jump = (pair[1] - pair[0]).abs();
            assert!(
                jump <= 2000,
                "single BCLK write jumped {jump} kHz ({} -> {}), exceeding 2000 kHz safety cap",
                pair[0],
                pair[1]
            );
            let next_mhz = pair[1] as f64 / 1000.0;
            let phys_jump = (next_mhz - phys_mhz).abs();
            assert!(
                phys_jump <= 2.26,
                "single BCLK write jumped {phys_jump:.3} MHz from physical {phys_mhz:.3} -> {next_mhz:.3}"
            );
            let moved = phys_jump >= 1.5
                || (phys_mhz > 100.0 && next_mhz == 101.0)
                || (phys_mhz > 100.5 && next_mhz == 100.0);
            if moved {
                phys_mhz = if next_mhz == 101.0 { 100.79 } else { next_mhz + 0.25 };
            }
        }
    }

    #[test]
    fn oc_mailbox_bclk_rolls_back_when_mailbox_ignores_write() {
        let d = FakeDriver::new();
        d.state().ignore_bclk = true;
        let ctl = BclkController::new_oc_mailbox(OcMailbox::new(d.clone(), 0), Box::new(|| Some(100.0)));
        assert!(ctl.capture_baseline().unwrap());
        assert!(!ctl.set_bclk(101.0, None).unwrap());
        assert!(ctl.status().contains("did not retain"));
    }
}
