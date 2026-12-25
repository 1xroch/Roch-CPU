//! MSI board-side CPU-core regulator startup and the regulator-plus-mailbox override writes.

use std::sync::Arc;

use anyhow::{Result, bail};

use super::{HardwareModel, msi_board};
use crate::hw::core_page_probe::{CorePageSnapshot, CorePageVerificationResult};
use crate::hw::core_voltage_pair_transaction;
use crate::hw::ec_mailbox::EcMailbox;
use crate::hw::msi_core_voltage::MsiCoreVoltage;
use crate::hw::msi_richtek_core_voltage::{MsiRichtekCoreVoltage, RichtekState};
use crate::hw::native::lock;
use crate::hw::oc_mailbox::{OcMailbox, VfDomainSettings};
use crate::hw::super_io::SuperIoKind;

/// Builds the startup controller from an EC mailbox. Production always uses
/// [`MsiCoreVoltage::try_create_for_startup`]; inert tests substitute an isolated fake.
pub(crate) type CoreVoltageStartupFactory<'a> =
    &'a dyn Fn(&EcMailbox) -> (Option<MsiCoreVoltage>, CorePageVerificationResult);

impl HardwareModel {
    pub fn core_voltage_initialization_result(&self) -> Option<CorePageVerificationResult> {
        lock(&self.core_voltage_initialization).clone()
    }

    pub fn core_voltage_target_read_status(&self) -> String {
        if let Some(cv) = self.core_voltage() {
            return cv.target_read_status();
        }
        if let Some(rt) = self.richtek_core_voltage() {
            return rt.target_read_status();
        }
        self.core_voltage_status()
    }

    pub fn core_voltage_target_read_failed(&self) -> bool {
        self.core_voltage().is_some_and(|cv| cv.target_read_failed())
            || self.richtek_core_voltage().is_some_and(|rt| rt.target_read_failed())
    }

    /// Probes for a Richtek RT3628AE core regulator (EC-I2C 0x42 / 0x40) only after the Renesas
    /// 0xC6 startup check cleanly confirmed no regulator answers at 0xC6. Strictly read-only.
    pub(super) fn try_initialize_richtek_core_voltage(&self, mailbox: &EcMailbox, renesas: &CorePageVerificationResult) {
        if self.core_voltage().is_some() || self.richtek_core_voltage().is_some() {
            return;
        }
        let absent_at_c6 = !renesas.succeeded
            && renesas.original_page == Some(0)
            && renesas.snapshot == Some(CorePageSnapshot::new(0, 0, 0));
        if !absent_at_c6 {
            return;
        }
        let vcore = self.super_io().and_then(|s| s.read_vcore());
        let (rt, status) = MsiRichtekCoreVoltage::try_create(mailbox, vcore);
        if let Some(rt) = rt {
            let _ = self.richtek_core_voltage.set(Arc::new(rt));
            *lock(&self.core_voltage_status) = "Core voltage ready (Richtek RT3628AE).".into();
            self.emit(&format!("CPU core regulator (Richtek): {status} Editable target enabled."));
        } else {
            self.emit(&format!("CPU core regulator (Richtek): {status}"));
        }
    }

    /// One bounded startup attempt. Reuses the existing identified EC/driver; no discovery,
    /// driver lifecycle, Intel-mailbox command, voltage or mode write occurs here.
    /// A failed snapshot or PAGE restoration leaves the control disabled. Later calls return
    /// the same recorded result without accessing hardware; refresh never invokes this method.
    pub fn initialize_core_voltage(&self) -> CorePageVerificationResult {
        self.initialize_core_voltage_core(&MsiCoreVoltage::try_create_for_startup)
    }

    // The private seam permits inert tests to substitute an already-isolated fake controller.
    // Production always uses the fixed factory above; capability gates and once caching are shared.
    pub(crate) fn initialize_core_voltage_core(&self, startup_factory: CoreVoltageStartupFactory<'_>) -> CorePageVerificationResult {
        let mut recorded = lock(&self.core_voltage_initialization);
        if let Some(r) = recorded.as_ref() {
            return r.clone();
        }
        let restriction: Option<String> = if !self.driver().is_some_and(|d| d.is_open()) {
            Some("Hardware access is unavailable.".into())
        } else if self.cpu().is_none() {
            Some("An Intel CPU is required.".into())
        } else if let Some(r) = self.voltage_access_restriction() {
            Some(r)
        } else if !self.mailbox_available() {
            Some("The Intel OC mailbox is unavailable.".into())
        } else if !self.super_io().is_some_and(|s| s.kind() == SuperIoKind::NuvotonEc) {
            Some("A supported MSI embedded controller is unavailable.".into())
        } else if !msi_board(self.smbios()) {
            Some("The MSI board identity is not confirmed.".into())
        } else {
            None
        };

        let result = match restriction {
            Some(restriction) => CorePageVerificationResult {
                succeeded: false,
                original_page: None,
                restored_page: None,
                snapshot: None,
                status: restriction,
                page_selection_attempted: false,
                page_restoration_attempted: false,
                diagnostic_lines: Vec::new(),
            },
            None => {
                let (control, result) = startup_factory(&EcMailbox::new(self.super_io().unwrap()));
                if let Some(c) = control {
                    let _ = self.core_voltage.set(Arc::new(c));
                }
                result
            }
        };

        *recorded = Some(result.clone());
        *lock(&self.core_voltage_status) = if result.succeeded {
            "Core voltage ready.".into()
        } else {
            format!("Core voltage unavailable: {}", result.status)
        };
        self.emit(&format!(
            "CPU core regulator startup: {}{}",
            result.status,
            if result.succeeded { " Editable target enabled." } else { " Control left disabled." }
        ));
        for line in &result.diagnostic_lines {
            self.emit(&format!("CPU core startup I/O: {line}"));
        }
        result
    }
}

pub(super) fn write_msi_core_override(regulator: &MsiCoreVoltage, mailbox: &OcMailbox, volts: f64) -> Result<()> {
    core_voltage_pair_transaction::execute(
        regulator,
        || mailbox.read_domain(OcMailbox::DOMAIN_CORE),
        || regulator.set_override(volts),
        || mailbox.set_override(OcMailbox::DOMAIN_CORE, volts),
        || {
            let after = mailbox.read_domain(OcMailbox::DOMAIN_CORE)?;
            if !after.override_mode || (after.target_volts - volts).abs() > 0.0011 {
                bail!("Intel mailbox did not retain {volts:.3} V (read back {:.3} V)", after.target_volts);
            }
            Ok(())
        },
        |before| mailbox.write_domain(OcMailbox::DOMAIN_CORE, &before),
    )
}

/// Ends the override on both, and puts back the adaptive target the CPU started with, if it had one.
pub(super) fn clear_msi_core_override(
    regulator: &MsiCoreVoltage,
    mailbox: &OcMailbox,
    start: Option<&VfDomainSettings>,
) -> Result<()> {
    core_voltage_pair_transaction::execute(
        regulator,
        || mailbox.read_domain(OcMailbox::DOMAIN_CORE),
        || regulator.disable_override(),
        || match start.filter(|start| !start.override_mode) {
            Some(start) => mailbox.restore_target(OcMailbox::DOMAIN_CORE, start),
            None => mailbox.set_override(OcMailbox::DOMAIN_CORE, 0.0),
        },
        || {
            if mailbox.read_domain(OcMailbox::DOMAIN_CORE)?.override_mode {
                bail!("Intel mailbox remained in override mode");
            }
            Ok(())
        },
        |before| mailbox.write_domain(OcMailbox::DOMAIN_CORE, &before),
    )
}

/// Paired override write for MSI boards with a Richtek RT3628AE core regulator:
/// writes the RT3628AE Fixed VID first (atomic LSB->MSB latch), then syncs Intel OC mailbox
/// domain 0 to the same quantized target, rolling back the regulator if the mailbox rejects it.
pub(super) fn write_msi_richtek_core_override(
    regulator: &MsiRichtekCoreVoltage,
    mailbox: &OcMailbox,
    volts: f64,
) -> Result<()> {
    let rt_before = regulator.read_state()?;
    let mb_before = mailbox.read_domain(OcMailbox::DOMAIN_CORE)?;
    let after_rt = regulator.set_override(volts)?;
    let programmed = after_rt.programmed_volts();
    let mb_res = (|| -> Result<()> {
        mailbox.set_override(OcMailbox::DOMAIN_CORE, programmed)?;
        let after_mb = mailbox.read_domain(OcMailbox::DOMAIN_CORE)?;
        if !after_mb.override_mode || (after_mb.target_volts - programmed).abs() > 0.0011 {
            bail!("Intel mailbox did not retain {programmed:.3} V (read back {:.3} V)", after_mb.target_volts);
        }
        Ok(())
    })();
    if let Err(err) = mb_res {
        let _ = mailbox.write_domain(OcMailbox::DOMAIN_CORE, &mb_before);
        let _ = regulator.restore(rt_before);
        return Err(err);
    }
    Ok(())
}

/// Restores both the Richtek RT3628AE and Intel OC mailbox domain 0 to their startup baselines.
pub(super) fn restore_msi_richtek_core_default(
    regulator: &MsiRichtekCoreVoltage,
    mailbox: &OcMailbox,
    rt_baseline: RichtekState,
    mb_baseline: Option<VfDomainSettings>,
) -> Result<()> {
    let rt_before = regulator.read_state()?;
    let mb_before = mailbox.read_domain(OcMailbox::DOMAIN_CORE)?;
    regulator.restore(rt_baseline)?;
    let mb_res = match &mb_baseline {
        Some(orig) => mailbox.write_domain(OcMailbox::DOMAIN_CORE, orig),
        None => mailbox.set_override(OcMailbox::DOMAIN_CORE, 0.0),
    };
    if let Err(err) = mb_res {
        let _ = mailbox.write_domain(OcMailbox::DOMAIN_CORE, &mb_before);
        let _ = regulator.restore(rt_before);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
#[path = "core_voltage_recovery_tests.rs"]
mod tests;
