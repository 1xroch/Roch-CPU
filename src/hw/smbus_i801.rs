//! Intel PCH SMBus host controller (the i801 family: bus 0, device 31, function 4)
//! driven through I/O ports. Used to reach the DDR5 SPD hubs and PMICs on the DIMMs.
// Linux drives the SMBus through the kernel adapter (smbus_kernel); this raw path is Windows.
#![cfg_attr(not(windows), allow(dead_code))]

use std::any::Any;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Result, bail};
#[cfg(windows)]
use windows_sys::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    CreateMutexExW, MUTEX_MODIFY_STATE, ReleaseMutex, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject,
};

#[cfg(windows)]
use super::native::{OwnedHandle, wide};
use super::native::{self, lock};
use super::{BusHold, KernelDriver, Smbus};

/// The named mutex HWiNFO, LibreHardwareMonitor and ZenStates take around SMBus transactions
/// (the .NET build's `new Mutex(false, @"Global\Access_SMBUS.HTP.Method")`).
#[cfg(windows)]
pub(crate) struct SmbusGlobalMutex(OwnedHandle);

/// The same name on Linux, as a lock file Roch Viewer also takes.
#[cfg(not(windows))]
pub(crate) struct SmbusGlobalMutex(native::NamedMutex);

#[cfg(not(windows))]
impl SmbusGlobalMutex {
    pub(crate) fn create() -> Option<SmbusGlobalMutex> {
        native::NamedMutex::create(Some(r"Global\Access_SMBUS.HTP.Method")).ok().map(SmbusGlobalMutex)
    }

    #[cfg(test)]
    pub(crate) fn named(name: &str) -> SmbusGlobalMutex {
        SmbusGlobalMutex(native::NamedMutex::create(Some(name)).unwrap())
    }

    pub(crate) fn wait(&self, timeout_ms: u32) -> bool {
        self.0.wait(timeout_ms)
    }

    pub(crate) fn release(&self) {
        let _ = self.0.release();
    }
}

#[cfg(windows)]
impl SmbusGlobalMutex {
    pub(crate) const NAME: &'static str = r"Global\Access_SMBUS.HTP.Method";

    /// `None` when the mutex cannot be created or opened (the .NET build then ran without it).
    pub(crate) fn create() -> Option<SmbusGlobalMutex> {
        // Open with the rights .NET's `new Mutex(false, name)` requests, not CreateMutexW's
        // MUTEX_ALL_ACCESS: a mutex another monitoring tool created with a restrictive DACL must
        // still be shared, or SPD/PMIC transactions would interleave with that tool's on the bus.
        const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
        let name = wide(Self::NAME);
        // SAFETY: FFI call with a valid NUL-terminated name; a null return is handled.
        let h = unsafe {
            CreateMutexExW(std::ptr::null(), name.as_ptr(), 0, MAXIMUM_ALLOWED | SYNCHRONIZATION_SYNCHRONIZE | MUTEX_MODIFY_STATE)
        };
        if h.is_null() { None } else { Some(SmbusGlobalMutex(OwnedHandle(h))) }
    }

    /// `WaitOne(500)`; an abandoned mutex is owned by the caller and counts as acquired.
    pub(crate) fn wait(&self, timeout_ms: u32) -> bool {
        // SAFETY: the handle is a live mutex handle owned by self.
        let r = unsafe { WaitForSingleObject(self.0.0, timeout_ms) };
        r == WAIT_OBJECT_0 || r == WAIT_ABANDONED
    }

    pub(crate) fn release(&self) {
        // SAFETY: the handle is a live mutex handle owned by self; failure is ignored like the C# catch.
        unsafe { ReleaseMutex(self.0.0) };
    }
}

/// Intel PCH SMBus host controller (the i801 family: bus 0, device 31, function 4)
/// driven through I/O ports. Used to reach the DDR5 SPD hubs and PMICs on the DIMMs.
pub struct SmbusI801 {
    drv: Arc<dyn KernelDriver>,
    /// The PCH's PCI bus: 0 on LGA1700, 0x80 on LGA1851 (Z890 and the other 800-series chipsets
    /// sit behind the SoC's own bus 0).
    bus: u8,
    base: u16,
    pci_id: u32,
    global_mutex: Option<SmbusGlobalMutex>,
    lock: Mutex<()>,
}

/// Where the PCH SMBus controller is looked for first: bus 0 (600/700-series, LGA1700), then
/// bus 0x80 (800-series, LGA1851), then every other bus.
const PREFERRED_BUSES: [u8; 2] = [0, 0x80];
const DEVICE: u8 = 31;
const FUNCTION: u8 = 4;

// Register offsets from the I/O base
const HST_STS: u16 = 0;
const HST_CNT: u16 = 2;
const HST_CMD: u16 = 3;
const XMIT_SLVA: u16 = 4;
const HST_D0: u16 = 5;
const HST_D1: u16 = 6;
const AUX_CTL: u16 = 0xD;

// HST_STS bits
const STS_BUSY: u8 = 0x01;
const STS_INTR: u8 = 0x02;
const STS_DEV_ERR: u8 = 0x04;
const STS_BUS_ERR: u8 = 0x08;
const STS_FAILED: u8 = 0x10;
const STS_INUSE: u8 = 0x40;
const STS_ERROR_FLAGS: u8 = STS_DEV_ERR | STS_BUS_ERR | STS_FAILED;
const STS_ALL_FLAGS: u8 = STS_BUSY | STS_INTR | STS_ERROR_FLAGS;

// HST_CNT bits
const CNT_START: u8 = 0x40;
const CNT_KILL: u8 = 0x02;
const PROTO_BYTE_DATA: u8 = 2 << 2;
const PROTO_WORD_DATA: u8 = 3 << 2;

const STS_BYTE_DONE: u8 = 0x80;

/// `Thread.SpinWait(n)`; see `native::spin_wait`.
fn spin_wait(iterations: u32) {
    native::spin_wait(iterations);
}

impl SmbusI801 {
    pub fn base_address(&self) -> u16 {
        self.base
    }

    pub fn pci_id(&self) -> u32 {
        self.pci_id
    }

    fn new(drv: Arc<dyn KernelDriver>, bus: u8, base_addr: u16, pci_id: u32) -> SmbusI801 {
        SmbusI801 { drv, bus, base: base_addr, pci_id, global_mutex: SmbusGlobalMutex::create(), lock: Mutex::new(()) }
    }

    /// The bus whose device 31 function 4 is an Intel SMBus controller (class 0C05), and its ID.
    fn locate(drv: &Arc<dyn KernelDriver>) -> Option<(u8, u32)> {
        let is_smbus = |bus: u8| -> Option<u32> {
            let id = drv.read_pci_config(bus, DEVICE, FUNCTION, 0).filter(|id| id & 0xFFFF == 0x8086)?;
            let class = drv.read_pci_config(bus, DEVICE, FUNCTION, 0x08)? >> 16;
            (class == 0x0C05).then_some(id)
        };
        PREFERRED_BUSES
            .into_iter()
            .chain((1..=0xFFu8).filter(|b| !PREFERRED_BUSES.contains(b)))
            .find_map(|bus| is_smbus(bus).map(|id| (bus, id)))
    }

    /// Returns `None` if the PCH SMBus controller is absent, hidden by the BIOS, or has no I/O window.
    pub fn try_create(drv: Arc<dyn KernelDriver>) -> (Option<SmbusI801>, String) {
        let Some((bus, id)) = Self::locate(&drv) else {
            return (
                None,
                "PCH SMBus controller (D31:F4) not visible - hidden by BIOS or unsupported chipset.".to_string(),
            );
        };
        let bar = drv.read_pci_config(bus, DEVICE, FUNCTION, 0x20).unwrap_or(0);
        let base_addr = (bar & 0xFFFE) as u16;
        if (bar & 1) == 0 || base_addr == 0 || base_addr == 0xFFFE {
            return (None, "PCH SMBus controller has no I/O base (SMB_BASE).".to_string());
        }
        let hstcfg = drv.read_pci_config(bus, DEVICE, FUNCTION, 0x40).unwrap_or(0);
        if (hstcfg & 1) == 0 {
            return (None, "PCH SMBus host interface is disabled (HST_EN=0).".to_string());
        }
        let status = format!("PCH SMBus 0x{:04X} (bus 0x{bus:02X}) at I/O 0x{:04X}", id >> 16, base_addr);
        (Some(SmbusI801::new(drv, bus, base_addr, id)), status)
    }

    fn inp(&self, off: u16) -> Result<u8> {
        self.drv.read_io_port_byte(self.base.wrapping_add(off))
    }

    fn out(&self, off: u16, v: u8) -> Result<()> {
        self.drv.write_io_port_byte(self.base.wrapping_add(off), v)
    }

    fn acquire(&self) -> bool {
        match &self.global_mutex {
            Some(m) => m.wait(500),
            None => true,
        }
    }

    fn release(&self) {
        if let Some(m) = &self.global_mutex {
            m.release();
        }
    }

    /// One transaction. A driver I/O error ends it as a failed transfer (`None`).
    fn transaction(&self, address: u8, command: u8, protocol: u8, read: bool, data: u16) -> Option<u16> {
        // Before `lock`: a thread keeping the bus for several transfers already has it, and would
        // otherwise wait here for one that is waiting for it.
        if !self.acquire() {
            return None;
        }
        let guard = lock(&self.lock);
        // Reading HST_STS claims INUSE_STS. Nothing is claimed when that read itself fails, so
        // nothing is handed back then: the write would release another agent's claim.
        let r = match self.inp(HST_STS) {
            Ok(sts) => {
                let r = self.transaction_core(sts, address, command, protocol, read, data);
                // A driver error part way returned before the release at the end of the
                // transaction, and the semaphore stayed claimed for every other tool.
                if r.is_err() {
                    let _ = self.out(HST_STS, STS_INUSE);
                }
                r
            }
            Err(e) => Err(e),
        };
        drop(guard);
        self.release();
        r.ok().flatten()
    }

    /// The transaction after the opening status read, `sts`.
    fn transaction_core(
        &self,
        mut sts: u8,
        address: u8,
        command: u8,
        protocol: u8,
        read: bool,
        data: u16,
    ) -> Result<Option<u16>> {
        let mut result: u16 = 0;
        if (sts & STS_BUSY) != 0 {
            self.out(HST_CNT, CNT_KILL)?;
            native::sleep_ms(1);
            self.out(HST_CNT, 0)?;
            sts = self.inp(HST_STS)?;
            if (sts & STS_BUSY) != 0 {
                // Reading HST_STS claimed INUSE_STS; hand it back even though nothing was sent.
                self.out(HST_STS, STS_INUSE)?;
                return Ok(None);
            }
        }
        if (sts & STS_ALL_FLAGS) != 0 {
            self.out(HST_STS, sts & STS_ALL_FLAGS)?;
        }

        self.out(XMIT_SLVA, (address << 1) | if read { 1 } else { 0 })?;
        self.out(HST_CMD, command)?;
        if !read {
            self.out(HST_D0, (data & 0xFF) as u8)?;
            if protocol == PROTO_WORD_DATA {
                self.out(HST_D1, (data >> 8) as u8)?;
            }
        }
        self.out(AUX_CTL, 0)?; // no PEC, no 32-byte buffer
        self.out(HST_CNT, protocol | CNT_START)?;

        let sw = Instant::now();
        loop {
            sts = self.inp(HST_STS)?;
            if (sts & STS_BUSY) == 0 && (sts & (STS_INTR | STS_ERROR_FLAGS)) != 0 {
                break;
            }
            spin_wait(50);
            if sw.elapsed().as_millis() >= 100 {
                break;
            }
        }

        let ok = (sts & STS_ERROR_FLAGS) == 0 && (sts & STS_INTR) != 0;
        if ok && read {
            result = self.inp(HST_D0)? as u16;
            if protocol == PROTO_WORD_DATA {
                result |= (self.inp(HST_D1)? as u16) << 8;
            }
        }
        self.out(HST_STS, sts & STS_ALL_FLAGS)?; // clear status
        self.out(HST_STS, STS_INUSE)?; // release the in-use semaphore
        Ok(if ok { Some(result) } else { None })
    }

    // NOTE: a QuickCommand() scan lived here. Driving a bare address phase across every
    // address hung this board's SMBus - afterwards no device answered at all, including the DDR5
    // SPD hubs, and only a power cycle brought it back. Detect devices with a byte read instead.
    //
    // A byte-at-a-time block read lived here too, with no caller. It went rather than be fixed:
    // after a KILL it cleared the status it had read before the KILL (leaving the FAILED flag the
    // KILL sets to fail the transfer it then started), and it released the bus without waiting
    // for the transfer's end, so another tool could start one under its STOP.

    /// Runs a recovery step under the same bus lock a transfer takes: a KILL or a soft reset under
    /// another tool's transaction would cut it off part way (a PMIC write among them).
    fn with_bus(&self, step: impl FnOnce() -> Result<String>) -> Result<String> {
        if !self.acquire() {
            bail!(
                "another tool holds the SMBus lock (Global\\Access_SMBUS.HTP.Method); close it and try again"
            );
        }
        let r = {
            let _g = lock(&self.lock);
            step()
        };
        self.release();
        r
    }

    /// Bring the host controller back to idle. A transaction that was killed part way, or an
    /// address phase a device never completed, leaves BUSY or the in-use semaphore set and every
    /// later transfer then fails. This is the recovery path for that.
    pub fn reset(&self) -> Result<String> {
        self.with_bus(|| self.reset_core())
    }

    fn reset_core(&self) -> Result<String> {
        let before = self.inp(HST_STS)?;
        for _ in 0..3 {
            self.out(HST_CNT, CNT_KILL)?;
            native::sleep_ms(2);
            self.out(HST_CNT, 0)?;
            native::sleep_ms(2);
            self.out(HST_STS, STS_ALL_FLAGS | STS_BYTE_DONE)?; // clear every latched flag
            self.out(HST_STS, STS_INUSE)?; // hand the in-use semaphore back
            native::sleep_ms(2);
            if (self.inp(HST_STS)? & STS_BUSY) == 0 {
                break;
            }
        }
        let after = self.inp(HST_STS)?;
        // That read claimed INUSE_STS again (any read of HST_STS does, when it is clear). A
        // recovery that ended holding it left every tool that honours the semaphore - Roch
        // Monitor through PawnIO's SmbusI801, for one - timing out on the DIMMs.
        self.out(HST_STS, STS_INUSE)?;
        Ok(format!("HST_STS 0x{before:02X} -> 0x{after:02X}"))
    }

    /// Soft-reset the host controller through HSTCFG (PCI 0:31:4 offset 0x40, bit 3 = SSRESET).
    /// Needed when HOST_BUSY latches high and a KILL will not clear it, which is what a killed
    /// or never-completed address phase leaves behind.
    pub fn hard_reset(&self) -> Result<String> {
        self.with_bus(|| self.hard_reset_core())
    }

    fn hard_reset_core(&self) -> Result<String> {
        let Some(cfg) = self.drv.read_pci_config(self.bus, DEVICE, FUNCTION, 0x40) else {
            return Ok("could not read HSTCFG".to_string());
        };
        let before = cfg;
        self.drv.write_pci_config(self.bus, DEVICE, FUNCTION, 0x40, cfg | 0x08); // SSRESET
        native::sleep_ms(10);
        self.drv.write_pci_config(self.bus, DEVICE, FUNCTION, 0x40, cfg & !0x08u32); // release, HST_EN preserved
        native::sleep_ms(10);
        self.out(HST_STS, STS_ALL_FLAGS | STS_BYTE_DONE)?;
        self.out(HST_STS, STS_INUSE)?;
        native::sleep_ms(10);
        let after = self.drv.read_pci_config(self.bus, DEVICE, FUNCTION, 0x40).unwrap_or(0);
        let sts = self.inp(HST_STS)?;
        self.out(HST_STS, STS_INUSE)?; // the read above claimed the semaphore; release it
        Ok(format!("HSTCFG 0x{before:02X} -> 0x{after:02X}, HST_STS now 0x{sts:02X}"))
    }
}

impl Smbus for SmbusI801 {
    fn description(&self) -> String {
        format!("PCH SMBus 0x{:04X} at I/O 0x{:04X}", self.pci_id >> 16, self.base)
    }

    fn read_byte(&self, address: u8, command: u8) -> Option<u8> {
        self.transaction(address, command, PROTO_BYTE_DATA, true, 0).map(|r| r as u8)
    }

    fn write_byte(&self, address: u8, command: u8, value: u8) -> bool {
        self.transaction(address, command, PROTO_BYTE_DATA, false, value as u16).is_some()
    }

    fn read_word(&self, address: u8, command: u8) -> Option<u16> {
        self.transaction(address, command, PROTO_WORD_DATA, true, 0)
    }

    fn exclusive(&self) -> Option<BusHold<'_>> {
        BusHold::take(self.global_mutex.as_ref(), 500)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Port I/O at an i801 at 0xEFA0 that records every write, reads HST_STS as idle, and fails
    /// reads of HST_STS or writes to one register when told to.
    struct Ports {
        writes: Mutex<Vec<(u16, u8)>>,
        fail_status_read: bool,
        fail_write_to: Option<u16>,
    }

    impl KernelDriver for Ports {
        fn name(&self) -> String {
            "simulation".into()
        }
        fn is_open(&self) -> bool {
            true
        }
        fn read_msr(&self, _index: u32, _cpu: i32) -> Option<u64> {
            None
        }
        fn write_msr(&self, _index: u32, _value: u64, _cpu: i32) -> bool {
            false
        }
        fn read_io_port_byte(&self, port: u16) -> Result<u8> {
            if port == 0xEFA0 + HST_STS && self.fail_status_read {
                bail!("driver error");
            }
            Ok(0)
        }
        fn read_io_port_word(&self, _port: u16) -> Result<u16> {
            bail!("not used")
        }
        fn read_io_port_dword(&self, _port: u16) -> Result<u32> {
            bail!("not used")
        }
        fn write_io_port_byte(&self, port: u16, value: u8) -> Result<()> {
            if Some(port) == self.fail_write_to {
                bail!("driver error");
            }
            lock(&self.writes).push((port, value));
            Ok(())
        }
        fn write_io_port_word(&self, _port: u16, _value: u16) -> Result<()> {
            bail!("not used")
        }
        fn write_io_port_dword(&self, _port: u16, _value: u32) -> Result<()> {
            bail!("not used")
        }
        fn read_pci_config(
            &self,
            _bus: u8,
            _device: u8,
            _function: u8,
            _offset: u16,
        ) -> Option<u32> {
            None
        }
        fn write_pci_config(
            &self,
            _bus: u8,
            _device: u8,
            _function: u8,
            _offset: u16,
            _value: u32,
        ) -> bool {
            false
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn bus(fail_status_read: bool, fail_write_to: Option<u16>) -> (Arc<Ports>, SmbusI801) {
        let ports = Arc::new(Ports {
            writes: Mutex::new(Vec::new()),
            fail_status_read,
            fail_write_to,
        });
        // No global mutex: a test must not hold the one HWiNFO and the others share.
        let smbus = SmbusI801 {
            drv: ports.clone(),
            bus: 0,
            base: 0xEFA0,
            pci_id: 0,
            global_mutex: None,
            lock: Mutex::new(()),
        };
        (ports, smbus)
    }

    #[test]
    fn a_driver_error_part_way_hands_the_in_use_semaphore_back() {
        let (ports, smbus) = bus(false, Some(0xEFA0 + HST_CMD));
        assert_eq!(smbus.read_byte(0x50, 0), None);
        let writes = lock(&ports.writes);
        assert_eq!(
            writes.last(),
            Some(&(0xEFA0 + HST_STS, STS_INUSE)),
            "{writes:X?}"
        );
    }

    #[test]
    fn a_failed_opening_read_claims_nothing_and_releases_nothing() {
        let (ports, smbus) = bus(true, None);
        assert_eq!(smbus.read_byte(0x50, 0), None);
        assert!(
            lock(&ports.writes).is_empty(),
            "released a semaphore it never claimed"
        );
    }
}
