//! Owns every hardware object and exposes the tunables as a flat list of [`Setting`]s that the
//! UI renders. All board-independent.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use anyhow::{Result, anyhow, bail};

use super::setting::{Setting, SettingGroup, WriteFn};
use crate::hw::amd_cpu::{AmdCore, AmdCpu};
use crate::hw::amd_smu::LayoutCheck;
use crate::hw::asus_board_control::{AsusBoardControl, SvidState};
use crate::hw::bclk_controller::BclkController;
use crate::hw::bclk_meter::BclkMeter;
use crate::hw::core_page_probe::CorePageVerificationResult;
use crate::hw::ddr5_dimm::Ddr5Dimm;
use crate::hw::ec_clock_gen::EcClockGen;
use crate::hw::ec_mailbox::EcMailbox;
use crate::hw::hypervisor_restrictions;
use crate::hw::intel_cpu::{IntelCpu, TurboState};
use crate::hw::msi_core_voltage::MsiCoreVoltage;
use crate::hw::msi_richtek_core_voltage::MsiRichtekCoreVoltage;
use crate::hw::native::{self, lock};
use crate::hw::oc_mailbox::OcMailbox;
use crate::hw::smbios::SmbiosInfo;
#[cfg(not(target_os = "linux"))]
use crate::hw::smbus_i801::SmbusI801;
#[cfg(not(target_os = "linux"))]
use crate::hw::smbus_piix4::SmbusPiix4;
use crate::hw::super_io::{SuperIo, SuperIoKind};
use crate::hw::vdd2_rail::Vdd2Rail;
use crate::hw::{KernelDriver, Smbus};

mod core_voltage_recovery;

/// Live readings shown in the header.
#[derive(Clone, Debug, Default)]
pub struct LiveStatus {
    pub package_temp_c: Option<i32>,
    pub core_mhz: Option<f64>,
    pub core_ratio: Option<i32>,
    pub e_core_ratio: Option<i32>,
    pub core_vid: Option<f64>,
    pub ring_ratio: Option<i32>,
    /// `ring_ratio` is a mesh's: a Core X part, with no E-cores and no Vcore for the board to read.
    pub mesh: bool,
    pub bclk_mhz: Option<f64>,
    pub package_watts: Option<f64>,
    /// Real Vcore at the VRM output, when a Super I/O can report it.
    pub vcore_vrm: Option<f64>,
}

pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// State the setting closures share with the model. It never holds the settings themselves, so
/// there is no reference cycle and dropping the model releases every hardware object.
struct Ctx {
    sinks: Mutex<Vec<LogSink>>,
    last_bclk: Mutex<Option<f64>>,
    // What was last written here, for the rows whose firmware has no read-back path.
    last_written: Mutex<HashMap<String, f64>>,
    last_co: Mutex<HashMap<i32, i32>>,
    table_read_at: Mutex<Option<Instant>>,
    bclk: OnceLock<Arc<BclkMeter>>,
    cpu: OnceLock<Arc<IntelCpu>>,
    amd: OnceLock<Arc<AmdCpu>>,
}

impl Ctx {
    fn emit(&self, msg: &str) {
        let sinks: Vec<LogSink> = lock(&self.sinks).clone();
        for s in sinks {
            s(msg);
        }
    }

    fn base_ratio(&self) -> i32 {
        self.cpu
            .get()
            .map(|c| c.base_ratio())
            .or_else(|| self.amd.get().map(|a| a.base_ratio()))
            .unwrap_or(0)
    }

    /// Blocking measurement; call from a background thread.
    ///
    /// Counts real core clocks (CPU_CLK_UNHALTED.CORE) against the ACPI timer. The older
    /// TSC-against-ACPI-timer method is only a fallback because it cannot see a BCLK change made
    /// after boot: the TSC runs from a fixed crystal here, so it keeps reporting the boot-time
    /// value however far BCLK is moved. Comparing against a vendor tool's live readback on a
    /// Z790MPOWER at 101.00 MHz: cycle counting gives 101.02, the TSC method still says 99.84.
    fn measure_bclk(&self) -> Option<f64> {
        let bclk = self.bclk.get().filter(|b| b.is_available())?;
        let base_ratio = self.base_ratio();
        if base_ratio == 0 {
            return None;
        }
        let r: Result<f64> = (|| {
            // Ryzen's TSC ticks at base clock x the P0 multiplier. The cycle-counter method below
            // reads Intel-only MSRs, so it is not tried there.
            if self.amd.get().is_some() {
                return bclk.measure_bclk_mhz(base_ratio, 60);
            }
            let core = self.cpu.get().map(|c| c.first_p_thread()).unwrap_or(0);
            let cycles = bclk.measure_bclk_from_cycles(core, 150)?;
            // On LGA2066 the cycle count reads 0.2-0.3 % low (99.65 against the 99.89 MHz the TSC
            // and CPU-Z give, i9-10900X), so it only decides whether the clock has moved since
            // boot; while it has not, the TSC has the better figure.
            if self.cpu.get().is_some_and(|c| c.is_hedt()) {
                let boot = bclk.measure_bclk_mhz(base_ratio, 60)?;
                return Ok(cycles.filter(|v| (v / boot - 1.0).abs() > 0.006).unwrap_or(boot));
            }
            match cycles {
                Some(v) => Ok(v),
                None => bclk.measure_bclk_mhz(base_ratio, 60),
            }

        })();
        match r {
            Ok(v) => {
                *lock(&self.last_bclk) = Some(v);
                Some(v)
            }
            Err(e) => {
                self.emit(&format!("BCLK measure failed: {e}"));
                None
            }
        }
    }

    /// Refreshes the SMU power table at most every 300 ms; three rows read from it in a row.
    fn table_fresh(&self) -> bool {
        let Some(amd) = self.amd.get() else { return false };
        let smu = amd.smu();
        if !smu.table_readable() {
            return false;
        }
        let mut at = lock(&self.table_read_at);
        if at.is_some_and(|t| t.elapsed().as_millis() < 300) && smu.table().is_some() {
            return true;
        }
        let ok = smu.refresh_table();
        if ok {
            *at = Some(Instant::now());
        }
        // The last table stands in for one that could not be read, but not for one from before a write
        // (which clears `at`): that would show the old limit as the one in force.
        ok || (at.is_some() && smu.table().is_some())
    }
}

/// Owns every hardware object and exposes the tunables as a flat list of settings.
///
/// Fields are declared in the order the .NET model disposed them: the rows (and the closures
/// that hold hardware references) go first, the kernel driver last.
pub struct HardwareModel {
    settings: Mutex<Vec<Setting>>,
    asus_control: OnceLock<Arc<AsusBoardControl>>,
    /// The turbo table and per-core limits as the BIOS left them (LGA2066).
    startup_turbo: OnceLock<TurboState>,
    core_voltage: OnceLock<Arc<MsiCoreVoltage>>,
    richtek_core_voltage: OnceLock<Arc<MsiRichtekCoreVoltage>>,
    vdd2: OnceLock<Arc<Vdd2Rail>>,
    bclk_control: OnceLock<Arc<BclkController>>,
    super_io: OnceLock<Arc<SuperIo>>,
    #[cfg(target_os = "linux")]
    board_vr: OnceLock<Arc<crate::hw::board_vr::BoardVr>>,
    dimms: Mutex<Vec<Arc<Ddr5Dimm>>>,
    smbus: OnceLock<Arc<dyn Smbus>>,
    ctx: Arc<Ctx>,
    driver: OnceLock<Arc<dyn KernelDriver>>,

    smbios: SmbiosInfo,
    /// The full SMBIOS table, read through the helper once the driver is open: the raw table is
    /// root's on Linux, so `smbios` came from the strings sysfs gives everyone, without the
    /// AGESA string and the memory types.
    #[cfg(target_os = "linux")]
    raw_smbios: OnceLock<SmbiosInfo>,
    super_io_status: Mutex<String>,
    core_voltage_status: Mutex<String>,
    driver_status: Mutex<String>,
    smbus_status: Mutex<String>,
    mailbox_available: AtomicBool,
    voltage_access_restriction: Mutex<Option<String>>,
    /// True when the BIOS left the core domain in mailbox Override mode (fixed VID).
    bios_core_override: AtomicBool,
    oc_locked: AtomicBool,
    power_limits_locked: AtomicBool,

    // AMD
    smu_available: AtomicBool,
    smu_status: Mutex<String>,
    /// IsOverclockable flags from the SMU: bit 0 OC allowed, bit 1 power limits, bit 2 PBO.
    oc_capabilities: Mutex<Option<u32>>,
    /// The CPU's fused stock PPT / TDC / EDC, what "0" restores on those rows.
    stock_limits: Mutex<(Option<f64>, Option<f64>, Option<f64>)>,

    energy: Mutex<(f64, Option<Instant>)>,
    /// Set when an apply was measured not to reach the rail.
    core_voltage_ignored: AtomicBool,

    core_voltage_initialization: Mutex<Option<CorePageVerificationResult>>,
}

impl Default for HardwareModel {
    fn default() -> Self {
        Self::new()
    }
}

fn msi_board(smbios: &SmbiosInfo) -> bool {
    contains_ci(&smbios.board_manufacturer, "Micro-Star") || contains_ci(&smbios.system_manufacturer, "Micro-Star")
}

pub(crate) fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

fn is_amd_vendor() -> bool {
    let (_, ebx, ecx, edx) = native::cpuid(0, 0);
    let mut v = Vec::with_capacity(12);
    v.extend_from_slice(&ebx.to_le_bytes());
    v.extend_from_slice(&edx.to_le_bytes());
    v.extend_from_slice(&ecx.to_le_bytes());
    let vendor = String::from_utf8_lossy(&v);
    vendor == "AuthenticAMD" || vendor == "HygonGenuine"
}

fn opt0(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.0}")).unwrap_or_else(|| "n/a".into())
}

fn optq(v: Option<f32>) -> String {
    v.map(|x| format!("{x:.0}")).unwrap_or_else(|| "?".into())
}

impl HardwareModel {
    pub fn new() -> Self {
        Self::with_smbios(SmbiosInfo::read())
    }

    fn with_smbios(smbios: SmbiosInfo) -> Self {
        Self {
            settings: Mutex::new(Vec::new()),
            asus_control: OnceLock::new(),
            startup_turbo: OnceLock::new(),
            core_voltage: OnceLock::new(),
            richtek_core_voltage: OnceLock::new(),
            vdd2: OnceLock::new(),
            bclk_control: OnceLock::new(),
            super_io: OnceLock::new(),
            #[cfg(target_os = "linux")]
            board_vr: OnceLock::new(),
            dimms: Mutex::new(Vec::new()),
            smbus: OnceLock::new(),
            ctx: Arc::new(Ctx {
                sinks: Mutex::new(Vec::new()),
                last_bclk: Mutex::new(None),
                last_written: Mutex::new(HashMap::new()),
                last_co: Mutex::new(HashMap::new()),
                table_read_at: Mutex::new(None),
                bclk: OnceLock::new(),
                cpu: OnceLock::new(),
                amd: OnceLock::new(),
            }),
            driver: OnceLock::new(),
            smbios,
            #[cfg(target_os = "linux")]
            raw_smbios: OnceLock::new(),
            super_io_status: Mutex::new("not probed".into()),
            core_voltage_status: Mutex::new("not probed".into()),
            driver_status: Mutex::new("not loaded".into()),
            smbus_status: Mutex::new("not probed".into()),
            mailbox_available: AtomicBool::new(false),
            voltage_access_restriction: Mutex::new(None),
            bios_core_override: AtomicBool::new(false),
            oc_locked: AtomicBool::new(false),
            power_limits_locked: AtomicBool::new(false),
            smu_available: AtomicBool::new(false),
            smu_status: Mutex::new("not probed".into()),
            oc_capabilities: Mutex::new(None),
            stock_limits: Mutex::new((None, None, None)),
            energy: Mutex::new((0.0, None)),
            core_voltage_ignored: AtomicBool::new(false),
            core_voltage_initialization: Mutex::new(None),
        }
    }

    /// Subscribes to the log (the .NET `Log` event).
    pub fn on_log(&self, sink: impl Fn(&str) + Send + Sync + 'static) {
        lock(&self.ctx.sinks).push(Arc::new(sink));
    }

    fn emit(&self, msg: &str) {
        self.ctx.emit(msg);
    }

    fn emitter(&self) -> impl Fn(&str) + Send + Sync + Clone + 'static {
        let ctx = self.ctx.clone();
        move |m: &str| ctx.emit(m)
    }

    // ------------------------------------------------------------------ accessors
    pub fn driver(&self) -> Option<Arc<dyn KernelDriver>> {
        self.driver.get().cloned()
    }
    /// Intel LGA1700 path. `None` on AMD.
    pub fn cpu(&self) -> Option<Arc<IntelCpu>> {
        self.ctx.cpu.get().cloned()
    }
    /// AMD Zen path. `None` on Intel.
    pub fn amd(&self) -> Option<Arc<AmdCpu>> {
        self.ctx.amd.get().cloned()
    }
    pub fn is_amd(&self) -> bool {
        self.ctx.amd.get().is_some()
    }
    pub fn smbios(&self) -> &SmbiosInfo {
        #[cfg(target_os = "linux")]
        if let Some(full) = self.raw_smbios.get() {
            return full;
        }
        &self.smbios
    }
    pub fn bclk(&self) -> Option<Arc<BclkMeter>> {
        self.ctx.bclk.get().cloned()
    }
    pub fn smbus(&self) -> Option<Arc<dyn Smbus>> {
        self.smbus.get().cloned()
    }
    #[cfg(target_os = "linux")]
    pub fn board_vr(&self) -> Option<Arc<crate::hw::board_vr::BoardVr>> {
        self.board_vr.get().cloned()
    }
    pub fn super_io(&self) -> Option<Arc<SuperIo>> {
        self.super_io.get().cloned()
    }
    pub fn super_io_status(&self) -> String {
        lock(&self.super_io_status).clone()
    }
    /// Base-clock control, when the board's clock generator is reachable.
    pub fn bclk_control(&self) -> Option<Arc<BclkController>> {
        self.bclk_control.get().cloned()
    }
    pub fn asus_control(&self) -> Option<Arc<AsusBoardControl>> {
        self.asus_control.get().cloned()
    }
    /// CPU VDD2 control, when the board's regulator is reachable.
    pub fn vdd2(&self) -> Option<Arc<Vdd2Rail>> {
        self.vdd2.get().cloned()
    }
    /// MSI board-side CPU-core regulator control (Renesas at EC-I2C 0xC6).
    pub fn core_voltage(&self) -> Option<Arc<MsiCoreVoltage>> {
        self.core_voltage.get().cloned()
    }
    /// MSI board-side CPU-core regulator control (Richtek RT3628AE at EC-I2C 0x42/0x40).
    pub fn richtek_core_voltage(&self) -> Option<Arc<MsiRichtekCoreVoltage>> {
        self.richtek_core_voltage.get().cloned()
    }
    pub fn core_voltage_status(&self) -> String {
        lock(&self.core_voltage_status).clone()
    }
    pub fn dimms(&self) -> Vec<Arc<Ddr5Dimm>> {
        lock(&self.dimms).clone()
    }
    /// The rows. Do not hold the guard while calling into the model (apply, refresh, …).
    pub fn settings(&self) -> MutexGuard<'_, Vec<Setting>> {
        lock(&self.settings)
    }
    pub fn setting(&self, id: &str) -> Option<Setting> {
        lock(&self.settings).iter().find(|s| s.id.eq_ignore_ascii_case(id)).cloned()
    }
    pub fn driver_status(&self) -> String {
        lock(&self.driver_status).clone()
    }
    /// The way to the hardware was open and has closed for good: on Linux, the root helper stopped.
    pub fn access_lost(&self) -> bool {
        self.driver().is_some_and(|d| !d.is_open())
    }
    pub fn smbus_status(&self) -> String {
        lock(&self.smbus_status).clone()
    }
    pub fn mailbox_available(&self) -> bool {
        self.mailbox_available.load(Ordering::SeqCst)
    }
    pub fn voltage_access_restriction(&self) -> Option<String> {
        lock(&self.voltage_access_restriction).clone()
    }
    pub fn bios_core_override(&self) -> bool {
        self.bios_core_override.load(Ordering::SeqCst)
    }
    pub fn oc_locked(&self) -> bool {
        self.oc_locked.load(Ordering::SeqCst)
    }
    pub fn power_limits_locked(&self) -> bool {
        self.power_limits_locked.load(Ordering::SeqCst)
    }
    pub fn last_bclk(&self) -> Option<f64> {
        *lock(&self.ctx.last_bclk)
    }
    pub fn smu_available(&self) -> bool {
        self.smu_available.load(Ordering::SeqCst)
    }
    pub fn smu_status(&self) -> String {
        lock(&self.smu_status).clone()
    }
    pub fn oc_capabilities(&self) -> Option<u32> {
        *lock(&self.oc_capabilities)
    }
    pub fn pbo_allowed(&self) -> bool {
        match self.oc_capabilities() {
            None => true,
            Some(c) => (c & 0x4) != 0,
        }
    }
    pub fn stock_limits(&self) -> (Option<f64>, Option<f64>, Option<f64>) {
        *lock(&self.stock_limits)
    }
    pub fn core_voltage_ignored(&self) -> bool {
        self.core_voltage_ignored.load(Ordering::SeqCst)
    }

    // ---- header text that does not care which vendor is underneath
    pub fn cpu_name(&self) -> String {
        if let Some(c) = self.cpu() {
            return c.brand_string().to_string();
        }
        if let Some(a) = self.amd() {
            return a.brand_string().to_string();
        }
        "No CPU access".into()
    }
    /// Intel shows the generation under the CPU name; on AMD the brand string already says it all.
    pub fn cpu_generation(&self) -> String {
        self.cpu().map(|c| c.generation().to_string()).unwrap_or_default()
    }
    pub fn core_summary(&self) -> String {
        if let Some(c) = self.cpu() {
            let logical = c.logical_cpus().len();
            return if c.e_core_count() > 0 {
                format!("{}P + {}E / {}", c.p_core_count(), c.e_core_count(), logical)
            } else {
                format!("{} / {}", c.p_core_count(), logical)
            };
        }
        if let Some(a) = self.amd() {
            return format!("{} / {}", a.core_count(), a.logical_count());
        }
        String::new()
    }
    pub fn base_ratio(&self) -> i32 {
        self.ctx.base_ratio()
    }
    pub fn microcode_revision(&self) -> u32 {
        self.cpu()
            .map(|c| c.microcode_revision())
            .or_else(|| self.amd().map(|a| a.patch_level()))
            .unwrap_or(0)
    }

    // ------------------------------------------------------------------ initialization
    /// Opens the driver and probes the hardware. Never fails: failures are logged and the affected
    /// rows become unavailable.
    pub fn initialize(&self) {
        match crate::hw::open_driver() {
            Ok(drv) => {
                let status = crate::hw::driver_status(drv.as_ref());
                *lock(&self.driver_status) = status.clone();
                let _ = self.driver.set(drv);
                self.emit(&format!("Driver: {status}"));
                #[cfg(target_os = "linux")]
                if let Some(why) = crate::hw::linux::msr_write_restriction() {
                    self.emit(&format!("Warning: {why}. Register reads work; tuning writes will be refused."));
                }
                #[cfg(target_os = "linux")]
                self.read_raw_smbios();
            }
            Err(e) => {
                *lock(&self.driver_status) = "unavailable".into();
                self.emit(&format!("Driver error: {e}"));
                self.emit("Running in read-only / offline mode.");
            }
        }

        if let Some(driver) = self.driver() {
            if is_amd_vendor() {
                self.initialize_amd(&driver);
            } else {
                self.initialize_intel(&driver);
            }

            let b = BclkMeter::new(driver.clone());
            self.emit(&format!("BCLK: {}", b.status()));
            let _ = self.ctx.bclk.set(Arc::new(b));

            self.initialize_smbus(&driver);
            self.initialize_super_io(&driver);
            self.try_initialize_oc_mailbox_bclk();
            #[cfg(target_os = "linux")]
            if self.cpu().is_some() {
                self.initialize_board_vr(&driver);
            }
        }

        if self.cpu().is_some() {
            let (asus, asus_status) =
                AsusBoardControl::try_create(&self.smbios().board_manufacturer);
            if let Some(a) = asus {
                let _ = self.asus_control.set(Arc::new(a));
            }
            if contains_ci(&self.smbios().board_manufacturer, "ASUS") {
                self.emit(&format!("ASUS control: {asus_status}"));
            }
        }
        self.build_settings();
        self.refresh_all(true);
    }

    /// Linux: the raw SMBIOS table through the helper, when this process could not read it
    /// itself, so the AGESA string and the DIMM types (which name a DDR4 board's DRAM rail) are
    /// known as they are on Windows. Kept only when it names the same board sysfs did.
    #[cfg(target_os = "linux")]
    fn read_raw_smbios(&self) {
        use crate::hw::smbios::FirmwareTables;
        let Some(driver) = self.driver() else { return };
        if FirmwareTables::get(FirmwareTables::RSMB, 0).is_some() {
            return;
        }
        let Some(raw) = FirmwareTables::get_with(driver.as_ref(), FirmwareTables::RSMB, 0) else {
            return;
        };
        let full = SmbiosInfo::parse(&raw);
        let same_board = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
        if same_board(&full.board_product, &self.smbios.board_product)
            && same_board(&full.board_manufacturer, &self.smbios.board_manufacturer)
        {
            let _ = self.raw_smbios.set(full);
        }
    }

    fn initialize_smbus(&self, driver: &Arc<dyn KernelDriver>) {
        // On Linux the kernel's adapter driver owns the controller: go through it.
        #[cfg(target_os = "linux")]
        let (bus, st): (Option<Arc<dyn Smbus>>, String) = {
            let (b, s) = crate::hw::smbus_kernel::SmbusKernel::try_create(driver.clone(), self.is_amd());
            (b.map(|b| Arc::new(b) as Arc<dyn Smbus>), s)
        };
        #[cfg(not(target_os = "linux"))]
        let (bus, st): (Option<Arc<dyn Smbus>>, String) = if self.is_amd() {
            let (b, s) = SmbusPiix4::try_create(driver.clone());
            (b.map(|b| Arc::new(b) as Arc<dyn Smbus>), s)
        } else {
            let (b, s) = SmbusI801::try_create(driver.clone());
            (b.map(|b| Arc::new(b) as Arc<dyn Smbus>), s)
        };
        *lock(&self.smbus_status) = st.clone();
        self.emit(&format!("SMBus: {st}"));
        let Some(bus) = bus else { return };
        let _ = self.smbus.set(bus.clone());
        let found: Vec<Arc<Ddr5Dimm>> = Ddr5Dimm::probe(bus).into_iter().map(Arc::new).collect();
        if found.is_empty() {
            self.emit(if self.is_amd() {
                "No DDR5 SPD5118 hubs answer on the FCH SMBus port the BIOS left selected. The DIMMs may sit on another port of the FCH mux, which needs an MMIO write this driver cannot do; the memory rows stay hidden."
            } else {
                "No DDR5 SPD5118 hubs found on the SMBus (DDR4 board, or DIMM SMBus segment not routed through the PCH)."
            });
        }
        for d in &found {
            let pmic = if d.has_pmic() {
                format!("at 0x{:02X} ({})", d.pmic_address(), d.pmic_vendor())
            } else {
                "not reachable".into()
            };
            self.emit(&format!("{}: SPD at 0x{:02X}, PMIC {pmic}", d.slot_name(), d.spd_address()));
            if d.has_pmic() {
                self.emit(&format!("{}: {}", d.slot_name(), d.calibration_note()));
            }
        }
        lock(&self.dimms).extend(found);
    }

    /// The board's PMBus regulators, where the board wires them to an I2C bus Linux reaches.
    #[cfg(target_os = "linux")]
    fn initialize_board_vr(&self, driver: &Arc<dyn KernelDriver>) {
        use crate::hw::board_vr::{BoardVr, VrRail};
        let (vr, status) = BoardVr::try_create(driver.clone(), &self.smbios().board_product);
        let Some(vr) = vr else {
            if crate::hw::board_vr::board_is_mapped(&self.smbios().board_product) {
                self.emit(&format!("Board regulators: {status}"));
            }
            return;
        };
        let pages: Vec<String> = [VrRail::Vcore, VrRail::VccSa, VrRail::VnnAon]
            .iter()
            .map(|&r| match vr.read(r) {
                Ok(p) => format!(
                    "{} {:.3} V ({})",
                    r.name(),
                    p.output_mv as f64 / 1000.0,
                    if p.fixed() { format!("fixed at {:.3} V", p.target_mv as f64 / 1000.0) } else { "set by the CPU".into() }
                ),
                Err(e) => format!("{} unreadable: {e}", r.name()),
            })
            .collect();
        self.emit(&format!("Board regulators: {status}; {}", pages.join(", ")));
        let _ = self.board_vr.set(Arc::new(vr));
    }

    fn initialize_super_io(&self, driver: &Arc<dyn KernelDriver>) {
        if let Err(e) = self.try_initialize_super_io(driver) {
            self.emit(&format!("Super I/O error: {e}"));
        }
    }

    fn try_initialize_super_io(&self, driver: &Arc<dyn KernelDriver>) -> Result<()> {
        let (sio, status) = SuperIo::try_create(driver)?;
        *lock(&self.super_io_status) = status.clone();
        self.emit(&format!("Super I/O: {status}"));
        let Some(sio) = sio else { return Ok(()) };
        let sio = sio.with_board_rails(&self.smbios().board_product).with_ddr4_labels(self.smbios().is_ddr4());
        let hedt = self.cpu().is_some_and(|cpu| cpu.is_hedt());
        let sio = Arc::new(if hedt { sio.without_vcore() } else { sio });
        let _ = self.super_io.set(sio.clone());

        let rails = sio.read_rails();
        self.emit(&format!(
            "Board rails: {}",
            if rails.is_empty() {
                "none readable".to_string()
            } else {
                rails.iter().map(|r| format!("{} {:.3} V", r.name, r.volts)).collect::<Vec<_>>().join(", ")
            }
        ));

        // The clock generator sits on the EC's own I2C bus, so it is only reachable
        // where that mailbox exists. The clock controller reads its baseline and
        // does not change the clock until a value is applied.
        if !EcMailbox::is_supported(Some(&sio)) {
            return Ok(());
        }
        // The EC's regulator, clock-generator and VDD2 maps were read off Z790 boards. An
        // 800-series board with the same EC has a different clock generator and VR wiring, so
        // nothing on it is driven until it has been mapped the same way.
        if self.cpu().is_some_and(|c| !c.is_lga1700_family()) {
            self.emit("MSI EC found, but its core regulator, base clock and CPU VDD2 controls are only mapped on LGA1700 (Z690/Z790) boards; they stay off here.");
            return Ok(());
        }
        // One mailbox instance (and so one transaction lock) shared by the clock generator and
        // VDD2, as in the .NET model.
        let mailbox = EcMailbox::new(sio.clone());
        if self.cpu().is_some() && msi_board(self.smbios()) {
            // One bounded core-PAGE read/restore, before constructing the target row.
            // No voltage/mode target is changed, and periodic refresh never selects PAGE.
            let renesas = self.initialize_core_voltage();
            self.try_initialize_richtek_core_voltage(&mailbox, &renesas);
        }
        if let (Some(cpu), Some(meter)) = (self.cpu(), self.bclk().filter(|b| b.is_available())) {
            let measure = Box::new(move || meter.measure_bclk_from_cycles(cpu.first_p_thread(), 150).ok().flatten());
            let control = BclkController::new(EcClockGen::new(mailbox.clone()), measure);
            let captured = control.capture_baseline()?;
            let status = control.status();
            if control.baseline_mhz() > 0.0 {
                *lock(&self.ctx.last_bclk) = Some(control.baseline_mhz());
            }
            if captured {
                let _ = self.bclk_control.set(Arc::new(control));
            }
            self.emit(&format!("Clock generator: {status}"));
        }
        // The VDD2 regulator's 1.10-1.45 V window and step model were measured on DDR5 boards. On
        // a DDR4 board that EC input is the DRAM rail, so nothing here drives it.
        if sio.vdd2_input_is_dram() {
            self.emit("CPU VDD2: not on this DDR4 board (that input is the DRAM rail, shown read-only)");
            return Ok(());
        }
        let sio2 = sio.clone();
        let vdd2 = Vdd2Rail::new(mailbox, Box::new(move || sio2.read_voltage(SuperIo::RAIL_VDD2)));
        let ok = vdd2.capture_baseline()?;
        let status = vdd2.status();
        if ok {
            let _ = self.vdd2.set(Arc::new(vdd2));
        }
        self.emit(&format!("CPU VDD2: {status}"));
        Ok(())
    }

    /// Fallback live BCLK control through the Intel LGA1700 OC mailbox (`MSR 0x150 CMD 0x22/0x23`),
    /// the same interface MSI Dragon Power's `ADLClock` drives on boards without a discrete EC clock
    /// generator (such as MSI PRO Z790-P WIFI DDR4). Runs only when no EC clock generator was found.
    fn try_initialize_oc_mailbox_bclk(&self) {
        if self.bclk_control.get().is_some() || !self.mailbox_available() || self.oc_locked() {
            return;
        }
        let (Some(cpu), Some(meter)) = (self.cpu(), self.bclk().filter(|b| b.is_available())) else {
            return;
        };
        if !cpu.is_lga1700_family() {
            return;
        }
        let thread = cpu.first_p_thread();
        let control = BclkController::new_oc_mailbox(
            cpu.mailbox().clone(),
            Box::new(move || meter.measure_bclk_from_cycles(thread, 150).ok().flatten()),
        );
        match control.capture_baseline() {
            Ok(true) => {
                let status = control.status();
                if control.baseline_mhz() > 0.0 {
                    *lock(&self.ctx.last_bclk) = Some(control.baseline_mhz());
                }
                let _ = self.bclk_control.set(Arc::new(control));
                self.emit(&format!("Base clock control: {status}"));
            }
            Ok(false) => {
                self.emit(&format!("Base clock OC mailbox: {}", control.status()));
            }
            Err(e) => {
                self.emit(&format!("Base clock OC mailbox error: {e}"));
            }
        }
    }

    fn initialize_intel(&self, driver: &Arc<dyn KernelDriver>) {
        let r: Result<()> = (|| {
            let cpu = Arc::new(IntelCpu::new(driver.clone())?);
            let _ = self.ctx.cpu.set(cpu.clone());
            if cpu.hypervisor_present() {
                self.emit("Hypervisor detected. Register readback may be virtualized and does not prove a tuning change reached the CPU. VBS/Memory Integrity can restrict overclocking access.");
            }
            self.emit(&format!(
                "CPU: {} - {}, {}P + {}E cores, base ratio {}, TjMax {} C",
                cpu.brand_string(),
                cpu.generation(),
                cpu.p_core_count(),
                cpu.e_core_count(),
                cpu.base_ratio(),
                cpu.tj_max()
            ));
            if cpu.e_cores_disabled() {
                self.emit("E-cores are disabled in the BIOS; E-Core Ratio is shown disabled.");
            }
            if !cpu.is_known_desktop() {
                self.emit("Warning: this CPU is not a known LGA1700 (12th-14th Gen), LGA1851 (Core Ultra 200S) or LGA2066 (Core X) desktop part. Ratio/voltage controls may not behave as expected.");
            }
            if cpu.is_hedt() {
                match cpu.read_turbo_state() {
                    Ok(state) => _ = self.startup_turbo.set(state),
                    Err(e) => self.emit(&format!("Turbo table unreadable: {e}")),
                }
            }
            let oc_locked = cpu.is_oc_locked();
            self.oc_locked.store(oc_locked, Ordering::SeqCst);
            if oc_locked {
                self.emit("Warning: BIOS has set OC Lock (MSR 0x194 bit 20). Ratio and voltage changes will be rejected on this board/chipset.");
            }
            let mut mailbox_available = cpu.mailbox().is_available();
            if cpu.hypervisor_present() {
                let (restrictions, status) = hypervisor_restrictions::read_current_boot();
                self.emit(&status);
                let reason = hypervisor_restrictions::voltage_block_reason(&restrictions);
                if reason.is_some() {
                    mailbox_available = false;
                }
                *lock(&self.voltage_access_restriction) = reason;
            }
            self.mailbox_available.store(mailbox_available, Ordering::SeqCst);
            if !mailbox_available {
                self.emit(
                    &self
                        .voltage_access_restriction()
                        .unwrap_or_else(|| "OC mailbox (MSR 0x150) not responding; FIVR voltage rows disabled.".into()),
                );
            } else {
                match cpu.mailbox().read_domain(OcMailbox::DOMAIN_CORE) {
                    Ok(core) => {
                        self.bios_core_override.store(core.override_mode, Ordering::SeqCst);
                        self.emit(&format!("Startup OC mailbox core read succeeded (decoded): {core}"));
                        if core.override_mode {
                            self.emit(&format!(
                                "BIOS has the core voltage in Override mode ({:.3} V). \
                                 The board regulator path will also be probed before CPU Core Voltage is made writable; the measured Vcore rail is checked after each change.",
                                core.target_volts
                            ));
                        }
                    }
                    Err(e) => self.emit(&format!("Startup OC mailbox core read failed: {e}")),
                }
            }
            // Seed the RAPL package energy counter early so the first UI telemetry read
            // (after SMBus/Super I/O init finishes) already has a >200 ms delta for live watts.
            if let Ok((j, wrap)) = cpu.read_package_energy() {
                let _ = self.power_from_energy(j, wrap);
            }
            Ok(())
        })();
        if let Err(e) = r {
            self.emit(&format!("CPU init error: {e}"));
        }
    }

    fn initialize_amd(&self, driver: &Arc<dyn KernelDriver>) {
        let r: Result<()> = (|| {
            let amd = Arc::new(AmdCpu::new(driver.clone())?);
            let _ = self.ctx.amd.set(amd.clone());
            self.emit(&format!(
                "CPU: {} - {} ({}), family {:X}h model {:02X}h stepping {}, {} cores / {} threads, P0 ratio {}, microcode 0x{:08X}",
                amd.brand_string(),
                amd.code_name(),
                amd.generation(),
                amd.family(),
                amd.model(),
                amd.stepping(),
                amd.core_count(),
                amd.logical_count(),
                amd.base_ratio(),
                amd.patch_level()
            ));
            self.emit(&format!(
                "Topology: {}: {}",
                amd.topology_note(),
                amd.cores().iter().map(|c| format!("{}={}", c.label(), c.location())).collect::<Vec<_>>().join(", ")
            ));
            if !amd.is_supported() {
                self.emit("Warning: unknown Zen generation. The SMU message numbers of Zen 4 / Zen 5 are assumed; nothing is written until the SMU answers the test message.");
            }

            let smu = amd.smu();
            let available = smu.probe();
            self.smu_available.store(available, Ordering::SeqCst);
            *lock(&self.smu_status) = smu.status();
            self.emit(&format!("SMU: {}", smu.status()));
            if !available {
                return Ok(());
            }

            let caps = smu.read_oc_capabilities();
            *lock(&self.oc_capabilities) = caps;
            if let Some(caps) = caps {
                self.emit(&format!(
                    "SMU overclocking capabilities 0x{caps:X}: OC {}, power limits {}, PBO {}",
                    if caps & 1 != 0 { "allowed" } else { "locked" },
                    if caps & 2 != 0 { "adjustable" } else { "locked" },
                    if caps & 4 != 0 { "available" } else { "not available (enable Precision Boost Overdrive in the BIOS)" }
                ));
            }
            let stock = smu.read_stock_limits();
            *lock(&self.stock_limits) = stock;
            if stock.0.is_some() || stock.1.is_some() || stock.2.is_some() {
                self.emit(&format!(
                    "Stock limits fused into this CPU: PPT {} W, TDC {} A, EDC {} A (what 0 writes on those rows).",
                    opt0(stock.0),
                    opt0(stock.1),
                    opt0(stock.2)
                ));
            }
            if let Some((power, temp)) = smu.read_sustained_limits() {
                self.emit(&format!("Platform sustained limits: {power} W, {temp} C"));
            }

            match smu.locate_table() {
                Ok(ts) => {
                    self.emit(&format!("SMU {ts}"));
                    let module = native::app_dir().join("pawnio").join("RyzenSMU.bin");
                    let attached = smu.try_attach_pawn_io(&module);
                    let pawn = attached.is_ok();
                    let ps = match attached {
                        Ok(s) | Err(s) => s,
                    };
                    self.emit(&format!("Power table: {ps}"));
                    if !pawn {
                        self.emit("PPT/TDC/EDC rows show Auto (the BIOS value is not readable) until a value is written here.");
                    } else if !smu.refresh_table() {
                        self.emit(&format!("Power table read failed: {}", smu.last_table_error().unwrap_or_default()));
                    } else if let Some(layout) = smu.layout() {
                        self.emit(&format!(
                            "Limits in force from the table ({}): PPT {} W (drawing {:.1}), TDC {} A (drawing {:.1}), EDC {} A (drawing {:.1}), Tctl max {} C, socket {:.1} W",
                            layout.name,
                            optq(smu.ppt_limit()),
                            smu.ppt_value().unwrap_or(0.0),
                            optq(smu.tdc_limit()),
                            smu.tdc_value().unwrap_or(0.0),
                            optq(smu.edc_limit()),
                            smu.edc_value().unwrap_or(0.0),
                            optq(smu.thm_limit()),
                            smu.socket_power().unwrap_or(0.0)
                        ));
                    } else {
                        self.emit("The limit positions in this table version are not known; PPT/TDC/EDC rows show Auto until written.");
                    }
                }
                Err(ts) => self.emit(&format!("SMU power table: {ts}")),
            }
            if let Ok((j, wrap)) = amd.read_package_energy() {
                let _ = self.power_from_energy(j, wrap);
            }
            Ok(())
        })();
        if let Err(e) = r {
            self.emit(&format!("CPU init error: {e}"));
        }
    }

    fn build_settings(&self) {
        let mut rows = Vec::new();
        if self.is_amd() {
            self.build_amd_settings(&mut rows);
        } else {
            self.build_intel_settings(&mut rows);
            self.build_board_rails(&mut rows);
        }
        self.build_dimms(&mut rows);
        *lock(&self.settings) = rows;
    }

    // ------------------------------------------------------------------ Intel rows
    fn build_intel_settings(&self, rows: &mut Vec<Setting>) {
        let cpu = self.cpu();
        let hedt = cpu.as_ref().is_some_and(|c| c.is_hedt());

        // ---------------- clocks ----------------
        {
            let mut s = Setting::new("cpu_ratio", if hedt { "CPU Ratio" } else { "CPU Ratio (P-Core)" }, SettingGroup::Clocks);
            s.min = 8.0;
            s.max = 120.0;
            s.decimals = 2;
            s.require_read_back = true;
            if let Some(c) = cpu.clone() {
                // The BIOS's table falls as more cores work and each core has its own limit above
                // it. Writing back only the all-core ratio would leave every core at that one.
                if let Some(state) = self.startup_turbo.get().cloned() {
                    let d = c.clone();
                    s.restore_default = Some(Arc::new(move || d.restore_turbo_state(&state)));
                }
                let r = c.clone();
                s.read = Arc::new(move || Ok(Some(r.read_p_core_all_core_ratio()? as f64)));
                s.write = Some(Arc::new(move |v| c.write_p_core_all_core_ratio(v.round_ties_even() as i32)));
            }
            s.note = Some(if hedt {
                "The ratio with every core working (MSR 0x1AD). Setting it gives every core and every number of active cores this one ratio, so a value below the single-core turbo lowers that too. Reset puts back the BIOS's table and each core's own limit.".into()
            } else {
                "All-core P-core multiplier (MSR 0x1AD turbo ratio table). Use Per Core Ratio for the per-active-core-count table.".into()
            });

            s.available = cpu.is_some();
            rows.push(s);
        }
        {
            let e_enabled = cpu.as_ref().is_some_and(|c| c.e_cores_enabled());
            let has_e = cpu.as_ref().is_some_and(|c| c.has_e_core_support());
            let e_disabled = has_e && !e_enabled;
            let mut s = Setting::new("ecore_ratio", "E-Core Ratio", SettingGroup::Clocks);
            s.min = 8.0;
            s.max = 120.0;
            s.decimals = 2;
            s.require_read_back = true;
            if let (Some(c), true) = (cpu.clone(), has_e) {
                let r = c.clone();
                if e_enabled {
                    s.read = Arc::new(move || Ok(Some(r.read_e_core_all_core_ratio()? as f64)));
                    s.write = Some(Arc::new(move |v| c.write_e_core_all_core_ratio(v.round_ties_even() as i32)));
                } else {
                    // E-cores are disabled in the BIOS: keep the row visible (showing any stored
                    // MSR 0x650 ratio) but leave write=None so the UI grays it out and writes do nothing.
                    s.read = Arc::new(move || Ok(r.read_e_core_all_core_ratio().ok().filter(|&v| v > 0).map(|v| v as f64)));
                    s.disabled_label = Some("E-cores disabled".into());
                }
            }
            s.note = Some(if e_disabled {
                "All-core E-core multiplier (MSR 0x650). E-cores are disabled in the BIOS, so changing this ratio has no effect. Re-enable E-cores in the BIOS to adjust it.".into()
            } else {
                "All-core E-core multiplier (MSR 0x650).".into()
            });
            s.available = has_e;
            // Core X has one kind of core: no row, rather than one that can never apply.
            if !hedt {
                rows.push(s);
            }
        }
        {
            let mut s = Setting::new("ring_ratio", if hedt { "Mesh Ratio" } else { "Ring Ratio" }, SettingGroup::Clocks);
            s.min = 4.0;
            s.max = 120.0;
            s.decimals = 1;
            s.require_read_back = true;
            if let Some(c) = cpu.clone() {
                let r = c.clone();
                s.read = Arc::new(move || Ok(Some(r.read_ring_ratio()?.0 as f64)));
                s.write = Some(Arc::new(move |v| c.write_ring_ratio(v.round_ties_even() as i32, None)));
            }
            s.note = Some(if hedt {
                "Maximum mesh multiplier (MSR 0x620): the cache and memory controllers' clock. The running mesh clock can be lower than this limit.".into()
            } else {
                "Maximum ring/uncore multiplier. Verifies MSR 0x620 and updates the additional mailbox ceiling when one is reported. The running ring clock can be lower than this limit.".into()
            });
            s.available = cpu.is_some();
            rows.push(s);
        }
        self.add_bclk_row(rows);

        // ---------------- FIVR voltages via OC mailbox ----------------
        let mb_ok = cpu.is_some() && self.mailbox_available();
        let msi = msi_board(self.smbios());
        let restriction = self.voltage_access_restriction();
        let core_voltage = self.core_voltage();
        let richtek_core = self.richtek_core_voltage();
        // Read each FIVR domain once up front so both availability probing and startup-override
        // capture reuse the same mailbox read instead of querying every domain twice.
        let cached_domains: [Option<crate::hw::oc_mailbox::VfDomainSettings>; 6] = std::array::from_fn(|d| {
            if !mb_ok {
                return None;
            }
            cpu.as_ref().and_then(|c| c.mailbox().read_domain(d as i32).ok())
        });
        let domain_cached = |d: i32| cached_domains.get(d as usize).and_then(|v| v.clone());
        let domain_readable = |d: i32| cached_domains.get(d as usize).is_some_and(|v| v.is_some());

        let add_domain = |id_prefix: &str, name: &str, domain: i32, min_v: f64, max_v: f64, available: bool| -> [Setting; 2] {
            let row_available =
                available && (domain != OcMailbox::DOMAIN_CORE || !msi || hedt || core_voltage.is_some() || richtek_core.is_some());
            let mut s = Setting::new(format!("{id_prefix}_v"), format!("{name} Voltage"), SettingGroup::Voltages);
            s.unit = "V".into();
            s.min = min_v;
            s.max = max_v;
            s.decimals = 3;
            if let (Some(c), true) = (cpu.clone(), mb_ok && row_available) {
                let cv = core_voltage.clone();
                let rt = richtek_core.clone();
                let rc = c.clone();
                s.read = Arc::new(move || {
                    if domain == OcMailbox::DOMAIN_CORE {
                        if let Some(cv) = &cv {
                            return cv.read_target_volts();
                        }
                        if let Some(rt) = &rt {
                            return rt.read_target_volts();
                        }
                    }
                    let st = rc.mailbox().read_domain(domain)?;
                    // MSI Dragon Power shows the programmed target even when firmware leaves the
                    // mode bit adaptive. In particular, the E-core L2 domain reports 1.050 V in
                    // target bits 19:8 while bit 20 is clear; hiding it as Auto loses a real value.
                    if st.target_volts > 0.0 {
                        return Ok(Some(st.target_volts));
                    }
                    // This editor represents the programmed target, never live VID or a shared rail.
                    // Showing telemetry here makes Apply skip a real requested override.
                    Ok(None)
                });
                let (wc, wcv, wrt) = (c.clone(), core_voltage.clone(), richtek_core.clone());
                s.write = Some(Arc::new(move |v| match (&wcv, &wrt, domain == OcMailbox::DOMAIN_CORE) {
                    (Some(reg), _, true) => write_msi_core_override(reg, wc.mailbox(), v),
                    (_, Some(rt), true) => write_msi_richtek_core_override(rt, wc.mailbox(), v),
                    // What was typed is what the rail gets, whatever offset the BIOS had on it.
                    _ if hedt => wc.mailbox().set_fixed(domain, v),
                    _ => wc.mailbox().set_override(domain, v),
                }));
                let (dc, dcv, drt) = (c.clone(), core_voltage.clone(), richtek_core.clone());
                // Rows are built once, at start-up, so this is what the BIOS left. Restoring a
                // domain the BIOS had in override mode to Auto instead (the .NET behaviour) drops
                // e.g. a fixed 1.189 V SA to adaptive voltage - which hard-froze the Z790 MPOWER
                // with overclocked DDR5. Put back the start-up target and mode; Auto only if it was Auto.
                let startup_domain = domain_cached(domain);
                let msi_startup = core_voltage.as_ref().and_then(|reg| reg.verified_baseline()).and_then(|b| b.target_volts());
                let rt_startup = richtek_core.as_ref().map(|rt| rt.verified_baseline());
                s.restore_default = Some(Arc::new(move || match (&dcv, &drt, domain == OcMailbox::DOMAIN_CORE) {
                    (Some(reg), _, true) => match msi_startup {
                        Some(v) => write_msi_core_override(reg, dc.mailbox(), v),
                        None => clear_msi_core_override(reg, dc.mailbox(), startup_domain.as_ref()),
                    },
                    (_, Some(rt), true) => restore_msi_richtek_core_default(
                        rt,
                        dc.mailbox(),
                        rt_startup.unwrap_or_else(|| rt.verified_baseline()),
                        startup_domain.clone(),
                    ),
                    _ if hedt => match &startup_domain {
                        Some(state) => dc.mailbox().write_domain(domain, state),
                        None => bail!("the start-up voltage state was not read"),
                    },
                    _ => match &startup_domain {
                        Some(state) => dc.mailbox().restore_target(domain, state),
                        None => dc.mailbox().set_override(domain, 0.0),
                    },
                }));
            }
            s.note = Some(restriction.clone().unwrap_or_else(|| {
                if hedt {
                    format!("Fixed voltage through Intel OC mailbox domain {domain}. The regulator for it is inside the CPU, so it works on any X299 board{}. It replaces any offset. Enter 0 to put back the start-up setting.", if domain == OcMailbox::DOMAIN_CORE { "; the VID on the live line follows it" } else { "" })
                } else if domain == OcMailbox::DOMAIN_CORE && core_voltage.is_some() {
                    "CPU-core override written to both the MSI board regulator and Intel OC mailbox, in the same order as MSI Dragon Power. Both targets are read back; a failure rolls the regulator back. Enter 0 to put back the start-up setting.".into()
                } else if domain == OcMailbox::DOMAIN_CORE && richtek_core.is_some() {
                    "CPU-core fixed VID written to both the MSI Richtek RT3628AE regulator (5 mV steps) and Intel OC mailbox. Both targets are read back and measured Vcore is checked; a failure rolls back. Enter 0 to restore the start-up voltage.".into()
                } else if domain == OcMailbox::DOMAIN_ECORE {
                    // MSI Dragon Power 1.0.0.25 reads this same domain (mailbox 0x80000510) and,
                    // when the target field is 0, displays a hard-coded 1.050 V (0x19A28 in its
                    // 1/100 mV units). That number is not read from the CPU, so it is not shown here.
                    "Programmed E-core L2 target through Intel OC mailbox domain 5. Auto means the CPU holds no target (MSI Dragon Power shows a built-in 1.050 V default in that case). Entering a value selects override mode; enter 0 to put back the start-up setting.".into()
                } else if domain == OcMailbox::DOMAIN_RING {
                    "Programmed ring override through Intel OC mailbox domain 2. Auto means no explicit target. Live VID is shown separately and is not measured Vcore.".into()
                } else {
                    format!("Programmed voltage target for domain {domain} through the Intel OC mailbox. Entering a value selects override mode; the board's load-line still affects the measured rail. Enter 0 to put back the start-up setting.")
                }
            }));
            s.available = mb_ok && row_available;

            let mut o = Setting::new(format!("{id_prefix}_off"), format!("{name} Voltage Offset"), SettingGroup::Voltages);
            o.unit = "mV".into();
            o.min = -500.0;
            o.max = 500.0;
            o.decimals = 0;
            if let (Some(c), true) = (cpu.clone(), mb_ok && available) {
                let rc = c.clone();
                o.read = Arc::new(move || Ok(Some((rc.mailbox().read_domain(domain)?.offset_volts * 1000.0).round_ties_even())));
                let wc = c.clone();
                o.write = Some(Arc::new(move |v| wc.mailbox().set_offset(domain, v / 1000.0)));
                // The step is finer than the whole millivolts the row shows, so the start-up value is
                // put back as it was read, not as it was displayed.
                let startup_domain = domain_cached(domain);
                o.restore_default = Some(Arc::new(move || match &startup_domain {
                    Some(state) => c.mailbox().restore_offset(domain, state),
                    None => bail!("the start-up voltage offset was not read"),
                }));
            }
            o.note = Some(
                restriction
                    .clone()
                    .unwrap_or_else(|| format!("Adaptive offset for voltage domain {domain} (mailbox 0x150). Negative values undervolt. Refused while the domain is in override mode; change the voltage target instead.")),
            );
            o.available = mb_ok && available;
            [s, o]
        };
        rows.extend(add_domain("core", "CPU Core", OcMailbox::DOMAIN_CORE, 0.600, 1.720, mb_ok && domain_readable(OcMailbox::DOMAIN_CORE)));

        if let Some(asus) = self.asus_control().filter(|a| a.baseline_svid().is_some()) {
            let index = rows.iter().position(|s| s.id == "core_v").unwrap();
            let mut s = Setting::new("core_v", "CPU Core Voltage target", SettingGroup::Voltages);
            s.unit = "V".into();
            s.min = 0.6;
            s.max = 1.7;
            s.decimals = 3;
            let (a1, a2, a3) = (asus.clone(), asus.clone(), asus.clone());
            s.read = Arc::new(move || a1.read_core_target());
            s.write = Some(Arc::new(move |v| a2.set_core_voltage(v)));
            s.restore_default = Some(Arc::new(move || {
                let baseline = a3.baseline_svid().ok_or_else(|| anyhow!("no ASUS core baseline"))?;
                a3.set_svid(baseline, AsusBoardControl::CORE_ID)
            }));
            s.require_read_back = true;
            s.note = Some("ASUS Global Core SVID Manual request, not a measured voltage. The applied target is read back from ASUS; measured Vcore is shown below it. The difference can vary with board regulation and load, even with BIOS settings on Auto. No automatic voltage compensation is applied. Enter 0 to restore the starting ASUS voltage state.".into());
            rows[index] = s;

            let index = rows.iter().position(|s| s.id == "core_off").unwrap();
            let mut o = Setting::new("core_off", "CPU Core Voltage Offset", SettingGroup::Voltages);
            o.unit = "mV".into();
            o.min = -500.0;
            o.max = 500.0;
            o.decimals = 0;
            o.require_read_back = true;
            let (a1, a2) = (asus.clone(), asus.clone());
            o.read = Arc::new(move || Ok(Some(a1.read_svid(AsusBoardControl::CORE_ID)?.offset_index as f64 - 999.0)));
            o.write = Some(Arc::new(move |v| {
                let state = a2.read_svid(AsusBoardControl::CORE_ID)?;
                if state.mode != 0 {
                    bail!("ASUS core voltage is in Manual mode; restore CPU Core to Auto before changing its adaptive offset.");
                }
                let idx = (v + 999.0).round_ties_even();
                if !(0.0..=u32::MAX as f64).contains(&idx) {
                    bail!("Arithmetic operation resulted in an overflow.");
                }
                a2.set_svid(SvidState { offset_index: idx as u32, ..state }, AsusBoardControl::CORE_ID)
            }));
            o.note = Some("ASUS adaptive SVID offset. Available for changes while CPU Core is in Auto/adaptive mode.".into());
            rows[index] = o;
        }
        // Arrow Lake has no E-core L2 rail of its own (domain 5 answers "invalid domain") and its
        // iGPU sits on a separate tile the mailbox does not reach (domain 1 refuses), measured on a
        // Core Ultra 7 270K Plus. Rows for domains that do not exist only showed a dead Auto, so
        // on LGA1851 they are left out rather than greyed.
        let arrow_lake = cpu.as_ref().is_some_and(|c| c.is_arrow_lake());
        let ecore_readable = mb_ok && domain_readable(OcMailbox::DOMAIN_ECORE);
        // Not gated on the E-core count: the L2 rail for that cluster exists and is settable even
        // when the E-cores are switched off in the BIOS, which is exactly what the vendor tool shows.
        // Core X has none of these three; its uncore is a domain of its own, 3 (5 and 4 refuse).
        if !hedt && (!arrow_lake || ecore_readable) {
            rows.extend(add_domain("ecore", "CPU E-Core L2", OcMailbox::DOMAIN_ECORE, 0.600, 1.520, ecore_readable));
        }
        rows.extend(add_domain("ring", if hedt { "Mesh" } else { "Ring" }, OcMailbox::DOMAIN_RING, 0.600, 1.520, mb_ok && domain_readable(OcMailbox::DOMAIN_RING)));
        if hedt {
            let readable = mb_ok && domain_readable(OcMailbox::DOMAIN_UNCORE);
            // Offset only: the i9-10900X answers a fixed voltage here with "invalid domain".
            let [_, offset] = add_domain("uncore", "CPU Uncore", OcMailbox::DOMAIN_UNCORE, 0.600, 1.350, readable);
            rows.push(offset);

        } else {
            rows.extend(add_domain("sa", "SA", OcMailbox::DOMAIN_SA, 0.600, 1.520, mb_ok && domain_readable(OcMailbox::DOMAIN_SA)));
        }
        // No GT rows without an integrated GPU: "F" parts (i5-14600KF and the like) have none, so
        // the GT domain is an empty slot and the rows only showed a meaningless Auto.
        let gt_readable = mb_ok && domain_readable(OcMailbox::DOMAIN_GT);
        if cpu.as_ref().is_none_or(|c| c.has_integrated_graphics()) && (!arrow_lake || gt_readable) {
            rows.extend(add_domain("gt", "GT (iGPU)", OcMailbox::DOMAIN_GT, 0.600, 1.520, gt_readable));
        }

        if let Some(asus) = self.asus_control() {
            let mut add_asus_rail = |prefix: &str, name: &str, id: u32, baseline: Option<SvidState>| {
                let Some(baseline) = baseline else { return };
                let Some(index) = rows.iter().position(|s| s.id == format!("{prefix}_v")) else { return };
                let mut s = Setting::new(
                    format!("{prefix}_v"),
                    format!("{name} Voltage{}", if id == AsusBoardControl::RING_ID { " target" } else { "" }),
                    SettingGroup::Voltages,
                );
                s.unit = "V".into();
                s.min = 0.7;
                s.max = 1.52;
                s.decimals = 3;
                s.require_read_back = true;
                let (a1, a2, a3) = (asus.clone(), asus.clone(), asus.clone());
                s.read = Arc::new(move || a1.read_voltage_target(id));
                s.write = Some(Arc::new(move |v| a2.set_rail_voltage(id, v)));
                s.restore_default = Some(Arc::new(move || a3.set_svid(baseline, id)));
                s.note = Some(format!(
                    "ASUS Manual voltage target through the board's dedicated control. Mode, target and offset are read back together; a failed request restores the previous state. Enter 0 to restore the startup state. {}",
                    if id == AsusBoardControl::RING_ID {
                        "Cache SVID request: ring and cores share the Vcore rail. There is no separate measured ring voltage; lowering this request alone may not lower Vcore."
                    } else {
                        "The Log shows the separate ASUS rail reading."
                    }
                ));
                rows[index] = s;
            };
            add_asus_rail("sa", "SA", AsusBoardControl::SA_ID, asus.baseline_sa());
            add_asus_rail("ecore", "CPU E-Core L2", AsusBoardControl::L2_ID, asus.baseline_l2());
            add_asus_rail("ring", "Ring", AsusBoardControl::RING_ID, asus.baseline_ring());
        }

        // A fixed core voltage does not take on Arrow Lake: a write of override mode with a
        // 1.310 V target read back as override with target 0 and ratio x55 (the 270K Plus, with
        // undervolt protection off), so the CPU discards the target in that encoding and the
        // write is rolled back. The offset works and stays; the fixed target is shown read-only.
        if arrow_lake && self.asus_control().is_none() {
            if let Some(row) = rows.iter_mut().find(|r| r.id == "core_v") {
                row.write = None;
                row.restore_default = None;
                row.note = Some("Read-only on Arrow Lake: the CPU discards a fixed core voltage written in this format (it reads back with no target), so only the offset below is offered. Use the BIOS for a fixed Vcore.".into());
            }
        }

        // On LGA1851 the same holds: domain 2 reports the core domain's IccMax, the shared VccIA.
        // On LGA1700 the ring has no rail of its own: it runs from the P-core Vcore rail, which is
        // why MSI Dragon Power offers no ring voltage at all. A mailbox ring target or offset only
        // adds a request the shared VR may or may not honour. Keep the ASUS Cache SVID row (a real
        // board control, built above in place of ring_v); drop the mailbox ring rows.
        let asus_ring = rows.iter().any(|s| s.id == "ring_v" && s.name.ends_with("target"));
        // Core X's mesh does have a rail of its own, so there both rows stay.
        if !hedt {
            rows.retain(|s| s.id != "ring_off" && (s.id != "ring_v" || asus_ring));
        }

        // ---------------- power limits ----------------
        if let Some(c) = &cpu {
            if let Ok(pl) = c.read_package_power_limits() {
                self.power_limits_locked.store(pl.locked, Ordering::SeqCst);
            }
        }
        let locked = self.power_limits_locked();
        for (id, name, which, note) in [
            ("pl1", "Power Limit 1 (PL1)", 1, "Long duration package power limit (MSR 0x610)."),
            ("pl2", "Power Limit 2 (PL2)", 2, "Short duration package power limit (MSR 0x610)."),
        ] {
            let mut s = Setting::new(id, name, SettingGroup::Power);
            s.unit = "W".into();
            s.min = 10.0;
            // The field's own ceiling (0x7FFF power units, 4095.875 W at 1/8 W), so the BIOS's
            // "unlimited" value found at start-up can be written back.
            s.max = cpu.as_ref().and_then(|c| c.power_unit().ok()).map_or(4095.875, |u| 0x7FFF as f64 * u);
            s.decimals = 0;
            if let Some(c) = cpu.clone() {
                let r = c.clone();
                s.read = Arc::new(move || {
                    let pl = r.read_package_power_limits()?;
                    Ok(Some(if which == 1 { pl.pl1 } else { pl.pl2 }))
                });
                if !locked {
                    s.write = Some(Arc::new(move |v| {
                        if which == 1 { c.write_package_power_limits(Some(v), None) } else { c.write_package_power_limits(None, Some(v)) }
                    }));
                }
            }
            s.note = Some(if locked { "Locked by BIOS (MSR 0x610 bit 63).".into() } else { note.into() });
            s.available = cpu.is_some();
            rows.push(s);
        }

        let mut s = Setting::new("pl1_time", "PL1 Time Window", SettingGroup::Power);
        s.unit = "s".into();
        s.min = 1.0;
        s.max = 448.0;
        s.decimals = 2;
        if let Some(c) = cpu.clone() {
            let r = c.clone();
            s.read = Arc::new(move || Ok(Some(r.read_package_power_limits()?.pl1_seconds)));
            if !locked {
                s.write = Some(Arc::new(move |v| c.write_pl1_seconds(v)));
            }
        }
        s.note = Some(if locked {
            "Locked by BIOS (MSR 0x610 bit 63).".into()
        } else {
            "How long power is averaged before PL1 holds it back (MSR 0x610). The CPU has four steps per doubling (16, 20, 24, 28, 32...), so the nearest is used.".into()
        });
        s.available = cpu.is_some();
        rows.push(s);
    }

    fn add_bclk_row(&self, rows: &mut Vec<Setting>) {
        let control = self.bclk_control();
        let oc_mailbox = control.as_ref().is_some_and(|c| c.is_oc_mailbox());
        let mut s = Setting::new("bclk", "Base Clock", SettingGroup::Clocks);
        s.min = if control.is_some() { BclkController::MIN_BCLK_MHZ } else { 10.0 };
        s.max = if control.is_some() { BclkController::MAX_BCLK_MHZ } else { 655.25 };
        s.decimals = 2;
        if let Some(c) = control.clone().filter(|c| c.is_oc_mailbox()) {
            let ctx = self.ctx.clone();
            s.read = Arc::new(move || {
                if let Ok(Some(mhz)) = c.read_target_mhz() {
                    *lock(&ctx.last_bclk) = Some(mhz);
                    return Ok(Some(mhz));
                }
                Ok(*lock(&ctx.last_bclk))
            });
        } else {
            let ctx = self.ctx.clone();
            s.read = Arc::new(move || Ok(*lock(&ctx.last_bclk)));
        }
        s.default_value = control.as_ref().map(|c| c.baseline_mhz());
        if let Some(c) = control.clone() {
            let (ctx, emit) = (self.ctx.clone(), self.emitter());
            let wc = c.clone();
            s.write = Some(Arc::new(move |v| {
                if !wc.set_bclk(v, Some(&emit))? {
                    bail!("{}", wc.status());
                }
                if wc.is_oc_mailbox() {
                    if let Ok(Some(mhz)) = wc.read_target_mhz() {
                        *lock(&ctx.last_bclk) = Some(mhz);
                    }
                } else {
                    ctx.measure_bclk();
                }
                Ok(())
            }));
            let ctx = self.ctx.clone();
            s.restore_default = Some(Arc::new(move || {
                if !c.restore()? {
                    bail!("{}", c.status());
                }
                if c.is_oc_mailbox() {
                    if let Ok(Some(mhz)) = c.read_target_mhz() {
                        *lock(&ctx.last_bclk) = Some(mhz);
                    }
                } else {
                    ctx.measure_bclk();
                }
                Ok(())
            }));
        }
        s.note = Some(if self.is_amd() {
            "Measured base clock: the time-stamp counter, which Ryzen runs at base clock x the P0 multiplier, \
             timed against the ACPI timer, which does not move with base clock. Read-only: no Windows write path \
             to the board's clock generator has been verified on AM5."
                .into()
        } else if self.asus_control().is_some() && control.is_none() {
            "Measured physical BCLK. The ASUS scalar target read back during testing, but the physical clock did not move. Live writes remain unavailable until a working clock-generator interface is verified.".into()
        } else if control.is_none() {
            "Real core clocks counted against the ACPI timer, so it tracks a BCLK change made anywhere - including \
             one made in BIOS or another tool while this is running. Read-only here: live BCLK control requires a \
             board with a discrete external clock generator reachable over the EC or an unlocked LGA1700 CPU OC \
             mailbox."
                .into()
        } else if oc_mailbox {
            "Set through the Intel OC mailbox (MSR 0x150 CMD 0x22/0x23, the same interface used by MSI Dragon Power \
             on boards without an external EC clock generator). Every step is verified against real CPU core cycles \
             timed by the ACPI timer, and any step that lands off target restores the start-up value. Enter 0 to put \
             back the start-up value."
                .into()
        } else {
            "Set through the board's clock generator, over the EC's own I2C bus. Every step is measured against the \
             ACPI timer, which does not move with the base clock, and anything that lands off target puts back the \
             value found at start-up. There is no ceiling on what you can ask for - where a board gives up is not \
             something this can know - but base clock scales the memory controller, the ring and the PCIe/DMI \
             reference with it, so a little goes a long way and past a point the machine simply stops. \
             Enter 0 to put back the start-up value."
                .into()
        });
        s.available = self.bclk().is_some_and(|b| b.is_available()) && self.base_ratio() > 0;
        rows.push(s);
    }

    // ------------------------------------------------------------------ AMD rows
    fn build_amd_settings(&self, rows: &mut Vec<Setting>) {
        let amd = self.amd().unwrap();
        let msgs = *amd.smu().messages();
        let live = self.smu_available();
        let pbo = live && self.pbo_allowed();
        let pbo_note = if pbo {
            ""
        } else {
            " PBO is reported as unavailable by the SMU: enable Precision Boost Overdrive in the BIOS, or the write will be rejected."
        };

        // ---------------- clocks ----------------
        {
            let mut s = Setting::new("fmax", "FMax", SettingGroup::Clocks);
            s.unit = "MHz".into();
            s.min = 1000.0;
            s.max = 8000.0;
            s.decimals = 0;
            let a = amd.clone();
            s.read = Arc::new(move || Ok(if live { a.smu().read_boost_limit_mhz().map(|v| v as f64) } else { None }));
            if live && msgs.rsmu_set_boost_limit_all != 0 {
                let a = amd.clone();
                s.write = Some(Arc::new(move |v| a.smu().set_boost_limit_mhz(v.round_ties_even() as i32)));
            }
            s.note = Some("Ceiling for the all-core boost clock (the SMU's boost limit, what the BIOS calls Max CPU Boost Clock Override / FMax). Raising it only helps if the CPU has thermal, current and power headroom left. 0 restores the start-up value.".into());
            s.available = live && msgs.has_boost_limit();
            rows.push(s);
        }
        self.add_bclk_row(rows);

        // ---------------- power / current limits ----------------
        let smu_layout_known = amd.smu().table_readable() && amd.smu().layout().is_some();
        let table_note = if smu_layout_known && cfg!(windows) {
            " Read back from the SMU power table through PawnIO."
        } else if smu_layout_known {
            " Read back from the SMU power table."
        } else if cfg!(windows) {
            " The SMU has no message that reports the limit in force and, without PawnIO, its power table cannot be read, so the row starts as Auto (whatever the BIOS set) and then shows what was written here."
        } else {
            " The SMU has no message that reports the limit in force, and this kernel does not let its power table be read (see the log), so the row starts as Auto (whatever the BIOS set) and then shows what was written here."
        };
        let stock = self.stock_limits();
        let stock_note = |v: Option<f64>, unit: &str| match v {
            Some(d) => format!(" Entering 0 writes the CPU's stock value ({d:.0} {unit}); the BIOS value itself only comes back with a reboot."),
            None => String::new(),
        };

        type Field = fn(&AmdCpu) -> Option<f32>;
        type Write = fn(&AmdCpu, f64) -> Result<()>;
        let limit_row = |id: &'static str,
                         name: &str,
                         unit: &str,
                         min: f64,
                         max: f64,
                         label: &'static str,
                         limit: Field,
                         write: Write,
                         writable: bool,
                         stock: Option<f64>,
                         note: String| {
            let mut s = Setting::new(id, name, SettingGroup::Power);
            s.unit = unit.into();
            s.min = min;
            s.max = max;
            s.decimals = 0;
            let (a, ctx) = (amd.clone(), self.ctx.clone());
            s.read = Arc::new(move || {
                if !live {
                    return Ok(None);
                }
                if ctx.table_fresh() {
                    if let Some(f) = limit(&a).filter(|f| *f > 0.0) {
                        return Ok(Some((f as f64).round_ties_even()));
                    }
                }
                Ok(lock(&ctx.last_written).get(id).copied())
            });
            // One path for a typed value and for "0" (the stock value): both are checked against
            // the power table and both drop the cached table, so the row's next read is fresh
            // rather than the one taken before the write.
            let (a, ctx) = (amd.clone(), self.ctx.clone());
            let put: WriteFn = Arc::new(move |v| {
                let before = if ctx.table_fresh() { limit(&a) } else { None };
                write(&a, v)?;
                lock(&ctx.last_written).insert(id.to_string(), v);
                let check = a.smu().verify_layout(id, &|| limit(&a), before, v);
                *lock(&ctx.table_read_at) = None;
                match check {
                    LayoutCheck::Followed => ctx.emit(&format!("{label}: the power table confirms {v:.0}.")),
                    LayoutCheck::Held(held) => ctx.emit(&format!(
                        "{label}: the SMU accepted {v:.0} but the power table holds {held:.0}: the firmware keeps its own limit there (an X3D part caps Tctl at its silicon maximum, for one), so {held:.0} is what is in force. If this CPU has no such cap, please report it with table version 0x{:08X}.",
                        a.smu().table_version()
                    )),
                    LayoutCheck::Distrusted => ctx.emit(&format!(
                        "{label}: the SMU accepted {v:.0} but the power table float this build expected for {label} did not follow. The limit is applied; this row now shows what is written here instead of reading it back. Please report your CPU and table version 0x{:08X}.",
                        a.smu().table_version()
                    )),
                    LayoutCheck::Unchecked => {}
                }
                Ok(())
            });
            if live && writable {
                s.write = Some(put.clone());
            }
            if live {
                if let Some(v) = stock {
                    s.restore_default = Some(Arc::new(move || put(v)));
                }
            }
            s.note = Some(note);
            s.available = live && writable;
            s
        };

        rows.push(limit_row(
            "ppt",
            "PPT (Package Power Tracking)",
            "W",
            5.0,
            2000.0,
            "PPT",
            |a| a.smu().ppt_limit(),
            |a, v| a.smu().set_ppt(v),
            msgs.has_power_limits(),
            stock.0,
            format!(
                "Total socket power the boost algorithm may use, in watts (SMU message SetPPTLimit).{table_note}{}{pbo_note}",
                stock_note(stock.0, "W")
            ),
        ));
        rows.push(limit_row(
            "tdc",
            "TDC (Thermal Design Current)",
            "A",
            5.0,
            2000.0,
            "TDC",
            |a| a.smu().tdc_limit(),
            |a, v| a.smu().set_tdc(v),
            msgs.has_current_limits(),
            stock.1,
            format!(
                "Sustained current the VRM may deliver on the core rail, in amperes, thermally limited (SetTDCVDDLimit).{table_note}{}{pbo_note}",
                stock_note(stock.1, "A")
            ),
        ));
        rows.push(limit_row(
            "edc",
            "EDC (Electrical Design Current)",
            "A",
            5.0,
            2000.0,
            "EDC",
            |a| a.smu().edc_limit(),
            |a, v| a.smu().set_edc(v),
            msgs.has_current_limits(),
            stock.2,
            format!(
                "Peak current the VRM may deliver on the core rail, in amperes (SetEDCVDDLimit).{table_note}{}{pbo_note}",
                stock_note(stock.2, "A")
            ),
        ));
        rows.push(limit_row(
            "tctl",
            "Thermal Limit (Tctl max)",
            "C",
            50.0,
            115.0,
            "Tctl max",
            |a| a.smu().thm_limit(),
            |a, v| a.smu().set_tctl_max(v),
            msgs.rsmu_set_tctl_max != 0,
            None,
            format!(
                "Temperature the boost algorithm holds the CPU to, in degrees C (SetTctlMax). Lower it to trade a little clock for a quieter, cooler CPU.{table_note}"
            ),
        ));

        // ---------------- PBO ----------------
        {
            let mut s = Setting::new("scalar", "PBO Scalar", SettingGroup::Pbo);
            s.unit = "x".into();
            s.min = 1.0;
            s.max = 10.0;
            s.decimals = 0;
            let a = amd.clone();
            s.read = Arc::new(move || Ok(if live { a.smu().read_scalar() } else { None }));
            if live && msgs.has_scalar() {
                let a = amd.clone();
                s.write = Some(Arc::new(move |v| a.smu().set_scalar(v)));
            }
            s.note = Some(format!(
                "Precision Boost Overdrive scalar, 1x to 10x: how far past the silicon's fused voltage/reliability envelope the boost algorithm may sustain. 1 is stock.{}{pbo_note}",
                if msgs.rsmu_get_scalar != 0 {
                    " Read back from the SMU; a read-back of 0 means the SMU is in manual overclock mode."
                } else {
                    ""
                }
            ));
            s.available = live && msgs.has_scalar();
            rows.push(s);
        }
        {
            let range = msgs.co_range;
            let mut s = Setting::new("co_all", "Curve Optimizer (all cores)", SettingGroup::Pbo);
            s.min = -(range as f64);
            s.max = range as f64;
            s.decimals = 0;
            let (a, ctx) = (amd.clone(), self.ctx.clone());
            let readback = msgs.has_curve_optimizer_readback();
            s.read = Arc::new(move || {
                if !live || !readback {
                    return Ok(lock(&ctx.last_written).get("co_all").copied());
                }
                let margins: Vec<Option<i32>> = a.cores().iter().map(|c| read_curve_optimizer_with(&a, &ctx, live, c)).collect();
                if margins.iter().any(|m| m.is_none()) {
                    return Ok(None);
                }
                let first = margins.first().copied().flatten();
                Ok(if margins.iter().all(|m| *m == first) { first.map(|v| v as f64) } else { None })
            });
            if live && msgs.has_curve_optimizer() {
                let (a, ctx) = (amd.clone(), self.ctx.clone());
                s.write = Some(Arc::new(move |v| {
                    let m = v.round_ties_even() as i32;
                    a.smu().set_curve_optimizer_all(m)?;
                    lock(&ctx.last_written).insert("co_all".into(), m as f64);
                    let mut co = lock(&ctx.last_co);
                    for c in a.cores().iter() {
                        co.insert(c.index, m);
                    }
                    Ok(())
                }));
                let (a, ctx) = (amd.clone(), self.ctx.clone());
                s.restore_default = Some(Arc::new(move || {
                    a.smu().set_curve_optimizer_all(0)?;
                    lock(&ctx.last_written).insert("co_all".into(), 0.0);
                    let mut co = lock(&ctx.last_co);
                    for c in a.cores().iter() {
                        co.insert(c.index, 0);
                    }
                    Ok(())
                }));
            }
            s.note = Some(format!(
                "One Curve Optimizer offset for every core, in counts ({} to +{range}; one count is roughly 3 to 5 mV). Negative undervolts. \
                 Auto means the cores currently differ: open the Curve Optimizer window for the per-core values. Entering 0 sets every core to 0.{pbo_note}",
                -range
            ));
            s.available = live && msgs.has_curve_optimizer();
            rows.push(s);
        }
    }

    /// Per-core Curve Optimizer margin from the SMU, or what was last written here when the firmware cannot report it.
    pub fn read_curve_optimizer(&self, core: &AmdCore) -> Option<i32> {
        let amd = self.amd()?;
        read_curve_optimizer_with(&amd, &self.ctx, self.smu_available(), core)
    }

    pub fn apply_curve_optimizer(&self, core: &AmdCore, margin: i32) -> Result<()> {
        let Some(amd) = self.amd().filter(|_| self.smu_available()) else { bail!("SMU not available.") };
        let smu = amd.smu();
        smu.set_curve_optimizer(core.ccd, core.core_in_ccd, margin)?;
        lock(&self.ctx.last_co).insert(core.index, margin);
        let rb = if smu.messages().has_curve_optimizer_readback() { smu.read_curve_optimizer(core.ccd, core.core_in_ccd) } else { None };
        self.emit(&format!(
            "Curve Optimizer {} ({}): set to {margin}{}.",
            core.label(),
            core.location(),
            rb.map(|r| format!(" (SMU reports {r})")).unwrap_or_default()
        ));
        if let Some(r2) = rb {
            if r2 != margin {
                bail!("the SMU accepted {margin} but reports {r2}.");
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ shared rows
    fn build_board_rails(&self, rows: &mut Vec<Setting>) {
        #[cfg(target_os = "linux")]
        self.add_board_vr_rows(rows);
        // Board rails come from the motherboard's regulators, not a CPU register. Only CPU VDD2 is
        // shown: it is settable on MSI EC boards. The read-only CPU AUX row was removed on request
        // (it could not be set, and its reading is still in the start-up Log line "Board rails").
        let Some(sio) = self.super_io() else { return };
        self.add_vdd2_row(rows, &sio);
    }

    /// VCCSA and VNNAON through the board's own regulator, where the board holds them fixed; Vcore
    /// shown with who controls it.
    #[cfg(target_os = "linux")]
    fn add_board_vr_rows(&self, rows: &mut Vec<Setting>) {
        use crate::hw::board_vr::VrRail;
        let Some(vr) = self.board_vr.get().cloned() else { return };
        for (id, name, rail, what) in [
            ("vr_vcore", "Vcore (board VR)", VrRail::Vcore, "the CPU cores and ring (VccIA)"),
            ("vr_vccsa", "VCCSA", VrRail::VccSa, "the SoC tile: memory controller and NGU fabric"),
            ("vr_vnnaon", "VNNAON", VrRail::VnnAon, "the always-on SoC rail, which also feeds the D2D link"),
        ] {
            let Ok(page) = vr.read(rail) else { continue };
            let (lo, hi) = rail.range();
            let mut s = Setting::new(id, name, SettingGroup::Board);
            s.unit = "V".into();
            s.min = lo;
            s.max = hi;
            s.decimals = 3;
            s.require_read_back = true;
            let r = vr.clone();
            s.read = Arc::new(move || r.read_target(rail));
            if page.fixed() {
                let (w, d) = (vr.clone(), vr.clone());
                let startup = page.target_mv as f64 / 1000.0;
                s.write = Some(Arc::new(move |v| w.set_target(rail, v)));
                s.restore_default = Some(Arc::new(move || d.set_target(rail, startup)));
                s.default_value = Some(startup);
                s.note = Some(format!(
                    "Target of the board regulator that powers {what}, written over PMBus to the same register the BIOS set it through. The regulator's own output reading is checked after every write. Enter 0 to put back {startup:.3} V."
                ));
            } else {
                s.note = Some(format!(
                    "Read-only: the CPU sets this rail over SVID. Changing it here would mean taking the rail away from the CPU, which this does not do. Output now {:.3} V.",
                    page.output_mv as f64 / 1000.0
                ));
            }
            s.available = true;
            rows.push(s);
        }
        // The CPU's SA request (OC mailbox domain 4) does not reach a rail the board holds fixed:
        // writing it changed nothing on the VCCSA sensor. Keep only the row that works.
        if vr.read(VrRail::VccSa).is_ok_and(|p| p.fixed()) && rows.iter().any(|r| r.id == "sa_v") {
            rows.retain(|r| r.id != "sa_v" && r.id != "sa_off");
            self.emit("SA: the board regulator holds VCCSA fixed, so the CPU's SA request has no effect here; VCCSA is set through the regulator instead (Board rails).");
        }
    }

    /// CPU VDD2. Measured at the Super I/O either way; settable as well where the regulator on the
    /// EC's I2C bus answers, which is what the vendor tool drives.
    fn add_vdd2_row(&self, rows: &mut Vec<Setting>, sio: &Arc<SuperIo>) {
        // MSI EC channel numbers are not labels for ASUS banked-Nuvoton inputs, nor for an ITE
        // board map that names its own input 4 (VDDCR_SOC on the X870 AORUS TACHYON ICE).
        if sio.kind() != SuperIoKind::NuvotonEc
            || !sio.named_rails().iter().any(|r| r.1 == SuperIo::RAIL_VDD2)
        {
            return;
        }
        match sio.read_voltage(SuperIo::RAIL_VDD2) {
            Some(v) if v >= 0.05 => {}
            _ => return,
        }
        if sio.vdd2_input_is_dram() {
            // Board group and a name the row-label shortener leaves alone ("DRAM ... Voltage" in
            // the Memory group is how the per-DIMM PMIC rows are spelled, and those are DDR5's).
            let mut s = Setting::new("board_dram_v", "DIMM VDD (DDR4)", SettingGroup::Board);
            s.unit = "V".into();
            s.min = 0.0;
            s.max = 5.0;
            s.decimals = 3;
            let r = sio.clone();
            s.read = Arc::new(move || Ok(r.read_voltage(SuperIo::RAIL_VDD2)));
            s.note = Some(
                "The DIMMs' supply on this DDR4 board, measured through the Super I/O. Read-only: it is set in the BIOS."
                    .into(),
            );
            s.available = true;
            rows.push(s);
            return;
        }
        let rail = self.vdd2();
        let mut s = Setting::new("cpu_vdd2", "CPU VDD2 Voltage", SettingGroup::Board);
        s.unit = "V".into();
        s.min = if rail.is_some() { Vdd2Rail::MIN_VOLTS } else { 0.0 };
        s.max = if rail.is_some() { Vdd2Rail::MAX_VOLTS } else { 5.0 };
        s.decimals = 3;
        let r = sio.clone();
        s.read = Arc::new(move || Ok(r.read_voltage(SuperIo::RAIL_VDD2)));
        s.default_value = rail.as_ref().map(|r| r.baseline_volts());
        if let Some(rail) = rail.clone() {
            let (w, emit) = (rail.clone(), self.emitter());
            s.write = Some(Arc::new(move |t| {
                if !w.set_volts(t, Some(&emit))? {
                    bail!("{}", w.status());
                }
                Ok(())
            }));
            s.restore_default = Some(Arc::new(move || {
                if !rail.restore()? {
                    bail!("{}", rail.status());
                }
                Ok(())
            }));
        }
        s.note = Some(if rail.is_none() {
            "CPU VDD2 (the memory controller's supply), measured at the board through the Super I/O.".into()
        } else {
            "CPU VDD2, the memory controller's supply. Set on the board's regulator over the EC's I2C bus, one \
             step at a time, with the rail measured after each step; anything that lands off target puts back \
             the value found at start-up. The reading is the Super I/O's measurement of the rail, so it sits a \
             little below what the regulator was asked for. Enter 0 to put back the start-up value."
                .into()
        });
        s.available = true;
        rows.push(s);
    }

    fn build_dimms(&self, rows: &mut Vec<Setting>) {
        for dimm in self.dimms() {
            let unverified = " Scale could not be verified against the PMIC ADC (secure-mode PMIC), so this row is read-only.";
            let slot = dimm.slot_name().to_string();
            let lower = slot.to_lowercase();

            let mut s = Setting::new(format!("{lower}_vdd"), format!("DRAM {slot} Voltage"), SettingGroup::Memory);
            s.unit = "V".into();
            s.min = Ddr5Dimm::VDD_MIN_V;
            s.max = dimm.vdd_ceiling_v();
            s.decimals = 3;
            let d = dimm.clone();
            s.read = Arc::new(move || Ok(d.read_vdd()));
            if dimm.vdd_verified() {
                let d = dimm.clone();
                s.write = Some(Arc::new(move |v| d.write_vdd(v)));
                s.limit_note = Some(Ddr5Dimm::step_limit_note(dimm.vdd_step_mv()).to_string());
            }
            s.note = Some(format!(
                "VDD set-point on the PMIC of {slot} (0x{:02X}, {}), register step {}.{}{}",
                dimm.pmic_address(),
                dimm.pmic_vendor(),
                if dimm.vdd_verified() { format!("{} mV", dimm.vdd_step_mv()) } else { "unknown".into() },
                if dimm.vdd_verified() { "" } else { unverified },
                if dimm.vdd_verified() && dimm.vdd_step_mv() == 5 { format!(" {}", Ddr5Dimm::step_limit_note(5)) } else { String::new() }
            ));
            s.available = dimm.has_pmic();
            rows.push(s);

            let mut s = Setting::new(format!("{lower}_vddq"), format!("DRAM {slot} VDDQ Voltage"), SettingGroup::Memory);
            s.unit = "V".into();
            s.min = Ddr5Dimm::VDDQ_MIN_V;
            s.max = dimm.vddq_ceiling_v();
            s.decimals = 3;
            let d = dimm.clone();
            s.read = Arc::new(move || Ok(d.read_vddq()));
            if dimm.vddq_verified() {
                let d = dimm.clone();
                s.write = Some(Arc::new(move |v| d.write_vddq(v)));
                if !dimm.has_vddq_extension() {
                    s.limit_note = Some(Ddr5Dimm::step_limit_note(dimm.vddq_step_mv()).to_string());
                }
            }
            s.note = Some(format!(
                "VDDQ set-point (PMIC SWC rail), register step {}.{}{}",
                if dimm.vddq_verified() { format!("{} mV", dimm.vddq_step_mv()) } else { "unknown".into() },
                if dimm.vddq_verified() { "" } else { unverified },
                if dimm.vddq_verified() && dimm.vddq_step_mv() == 5 && !dimm.has_vddq_extension() {
                    format!(" {}", Ddr5Dimm::step_limit_note(5))
                } else {
                    String::new()
                }
            ));
            s.available = dimm.has_pmic();
            rows.push(s);

            let mut s = Setting::new(format!("{lower}_vpp"), format!("DRAM {slot} VPP Voltage"), SettingGroup::Memory);
            s.unit = "V".into();
            s.min = Ddr5Dimm::VPP_MIN_V;
            s.max = Ddr5Dimm::VPP_MAX_V;
            s.decimals = 3;
            let d = dimm.clone();
            s.read = Arc::new(move || Ok(d.read_vpp()));
            if dimm.vpp_verified() {
                let d = dimm.clone();
                s.write = Some(Arc::new(move |v| d.write_vpp(v)));
            }
            s.note = Some(format!(
                "VPP set-point (PMIC SWD rail, 5 mV steps).{}",
                if dimm.vpp_verified() { "" } else { unverified }
            ));
            s.available = dimm.has_pmic();
            rows.push(s);
        }
    }

    // ------------------------------------------------------------------ refresh / apply
    pub fn refresh_all(&self, capture_defaults: bool) {
        let snapshot: Vec<Setting> = lock(&self.settings).clone();
        let core_baseline = self.core_voltage().and_then(|cv| cv.verified_baseline());
        let richtek_baseline = self.richtek_core_voltage().map(|rt| rt.verified_baseline());
        let mut results = Vec::with_capacity(snapshot.len());
        for s in &snapshot {
            let current = if !s.available {
                None
            } else {
                match (s.read)() {
                    Ok(v) => v,
                    // As in `refresh_row`: the last figure stands.
                    Err(_) if self.access_lost() => s.current,
                    Err(e) => {
                        self.emit(&format!("{}: read failed - {e}", s.name));
                        None
                    }
                }
            };
            results.push(current);
        }
        let mut rows = lock(&self.settings);
        for (row, current) in rows.iter_mut().zip(results) {
            row.current = current;
            if capture_defaults {
                row.default_value = match (&core_baseline, &richtek_baseline, row.id.as_str()) {
                    (Some(b), _, "core_v") => b.target_volts(),
                    (_, Some(b), "core_v") => b.target_volts(),
                    _ => row.default_value.or(row.current),
                };
            }
        }
    }

    /// Re-reads one row.
    pub fn refresh(&self, id: &str) {
        let Some(mut s) = self.setting(id) else { return };
        self.refresh_row(&mut s);
        self.store_row(&s);
    }

    fn refresh_row(&self, s: &mut Setting) {
        if !s.available {
            return;
        }
        match (s.read)() {
            Ok(v) => s.current = v,
            // Every read fails from here on. "Auto" on every row would be a claim about the hardware.
            Err(_) if self.access_lost() => {}
            Err(e) => {
                s.current = None;
                self.emit(&format!("{}: read failed - {e}", s.name));
            }
        }
    }

    fn store_row(&self, s: &Setting) {
        let mut rows = lock(&self.settings);
        if let Some(row) = rows.iter_mut().find(|r| r.id == s.id) {
            row.current = s.current;
            row.default_value = s.default_value;
            row.last_error = s.last_error.clone();
            row.last_result = s.last_result.clone();
        }
    }

    /// Average VID over a few samples; idle VID jitters, so one reading is not enough.
    fn sample_vid(&self) -> Option<f64> {
        let cpu = self.cpu()?;
        let mut sum = 0.0;
        for _ in 0..4 {
            sum += cpu.read_perf_status(cpu.first_p_thread()).ok()?.1;
            native::sleep_ms(25);
        }
        Some(sum / 4.0)
    }

    /// Mean and spread of the measured Vcore. The spread matters: the rail moves on its own with
    /// idle load, and without knowing that band a noise blip reads as a successful change.
    fn sample_vcore(&self, samples: usize) -> Option<(f64, f64)> {
        let asus = self.asus_control();
        let sio = self.super_io();
        if sio.is_none() && asus.is_none() {
            return None;
        }
        let mut vals = Vec::with_capacity(samples);
        for _ in 0..samples {
            let v = match &asus {
                Some(a) => Some(a.read_vcore().ok()?),
                None => sio.as_ref().and_then(|s| s.read_vcore()),
            };
            if let Some(v) = v.filter(|v| *v > 0.4 && *v < 2.5) {
                vals.push(v);
            }
            native::sleep_ms(30);
        }
        if vals.is_empty() {
            return None;
        }
        let mean = vals.iter().sum::<f64>() / vals.len() as f64;
        let max = vals.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let min = vals.iter().cloned().fold(f64::INFINITY, f64::min);
        Some((mean, max - min))
    }

    /// True when the row drives the core voltage, so an apply can be checked against the rail
    /// the VRM actually produces rather than trusting that the CPU's request was honoured.
    fn is_core_voltage_row(s: &Setting) -> bool {
        s.id == "core_v" || s.id == "core_off"
    }

    /// Applies one value by row id. Zero restores startup defaults, except on a row where 0 is a
    /// setting of its own (a voltage offset, a Curve Optimizer count): there it is written.
    pub fn apply(&self, id: &str, value: f64) -> bool {
        let Some(mut s) = self.setting(id) else { return false };
        let restore = value == 0.0 && !s.zero_is_value();
        let ok = self.apply_row(&mut s, value, restore);
        self.store_row(&s);
        ok
    }

    /// Puts one row back to its startup default (its own restore action, else the value read at
    /// start-up), whatever its range.
    pub fn restore_default(&self, id: &str) -> bool {
        let Some(mut s) = self.setting(id) else {
            return false;
        };
        let ok = self.apply_row(&mut s, 0.0, true);
        self.store_row(&s);
        ok
    }

    fn apply_row(&self, s: &mut Setting, value: f64, restore: bool) -> bool {
        s.last_error = None;
        s.last_result = None;
        let fail = |s: &mut Setting, message: String| {
            self.emit(&format!("{}: {message}", s.name));
            s.last_error = Some(message);
            false
        };
        let Some(write) = s.write.clone().filter(|_| s.available) else {
            let reason = s
                .disabled_label
                .as_ref()
                .map(|label| format!("{label}."))
                .unwrap_or_else(|| "unavailable or read-only.".into());
            return fail(s, reason);
        };
        if !value.is_finite() {
            return fail(s, "enter a finite number.".into());
        }
        if matches!(s.id.as_str(), "cpu_ratio" | "ecore_ratio" | "ring_ratio") && value != value.trunc() {
            return fail(s, "enter a whole-number multiplier.".into());
        }
        // A detected Super I/O does not necessarily have a valid Vcore channel. Do not claim a
        // rail check unless an actual plausible sample was captured. The MSI regulator path also
        // performs its own target-register readback.
        let rail_before = if Self::is_core_voltage_row(s) { self.sample_vcore(6) } else { None };
        let verify = rail_before.is_some();
        let vid_before = if verify { self.sample_vid() } else { None };
        let setting_before = s.current;
        let unit_suffix = if s.unit.is_empty() { String::new() } else { format!(" {}", s.unit) };
        // A limit that is not a whole display step (PL1's 4095.875 W shows as "4096") must still
        // accept the number the row shows: snap to the bound within half a display step.
        let half_step = 0.5 * 10f64.powi(-(s.decimals as i32));
        let value = if value > s.max && value - s.max <= half_step {
            s.max
        } else if value != 0.0 && value < s.min && s.min - value <= half_step {
            s.min
        } else {
            value
        };

        let r: Result<bool> = (|| {
            if restore {
                if let Some(restore) = s.restore_default.clone() {
                    restore()?;
                } else if let Some(d) = s.default_value {
                    write(d)?;
                } else {
                    return Ok(fail(s, "no default captured; nothing changed.".into()));
                }
                self.refresh_row(s);
                if s.require_read_back {
                    if let Some(expected) = s.default_value {
                        let retained = s.current.is_some_and(|actual| (actual - expected).abs() <= half_step);
                        if !retained {
                            let msg = format!(
                                "reset could not be verified (expected {}, read {}).",
                                s.format(expected),
                                s.current_text()
                            );
                            return Ok(fail(s, msg));
                        }
                    }
                }
                s.last_result = Some("restored".into());
                if Self::is_core_voltage_row(s) {
                    self.core_voltage_ignored.store(false, Ordering::SeqCst);
                }
                self.emit(&format!("{}: restored default ({}{unit_suffix}).", s.name, s.current_text()));
                return Ok(true);
            }
            if value < s.min || value > s.max {
                let mut msg = format!("{} is outside {}.", s.format(value), s.range_text());
                if value > s.max {
                    if let Some(n) = s.limit_note.as_ref().filter(|n| !n.is_empty()) {
                        msg += &format!(" {n}");
                    }
                }
                return Ok(fail(s, msg));
            }
            write(value)?;
            self.refresh_row(s);
            if s.require_read_back {
                let retained = s.current.is_some_and(|actual| (actual - value).abs() <= 0.5 * 10f64.powi(-(s.decimals as i32)));
                if !retained {
                    let msg = format!(
                        "request was not retained (requested {}, read back {}).",
                        s.format(value),
                        s.current_text()
                    );
                    return Ok(fail(s, msg));
                }
            }
            self.emit(&format!("{}: set to {}{unit_suffix} (now {}).", s.name, s.format(value), s.current_text()));
            if s.id == "core_v" && (self.core_voltage().is_some() || self.richtek_core_voltage().is_some()) {
                self.core_voltage_ignored.store(false, Ordering::SeqCst);
                self.emit(&format!("{}: MSI regulator and Intel mailbox both read back {} V.", s.name, s.current_text()));
            }
            let asus = self.asus_control();
            let asus_core = s.id == "core_v" && asus.as_ref().is_some_and(|a| a.baseline_svid().is_some());
            let asus_sa = s.id == "sa_v" && asus.as_ref().is_some_and(|a| a.baseline_sa().is_some());
            let asus_ecore = s.id == "ecore_v" && asus.as_ref().is_some_and(|a| a.baseline_l2().is_some());
            let asus_ring = s.id == "ring_v" && asus.as_ref().is_some_and(|a| a.baseline_ring().is_some());
            if asus_core {
                let a = asus.as_ref().unwrap();
                self.core_voltage_ignored.store(false, Ordering::SeqCst);
                let measured = a.read_vcore().ok().map_or_else(|| "unavailable".into(), |v| format!("{v:.3} V"));
                self.emit(&format!(
                    "ASUS Manual SVID target {} V retained; ASUS measured Vcore {measured}. Measured rail and requested target are different quantities; load-line behavior affects the rail.",
                    s.current_text(),
                ));
            } else if asus_sa || asus_ecore {
                let a = asus.as_ref().unwrap();
                let id = if asus_sa { AsusBoardControl::SA_ID } else { AsusBoardControl::L2_ID };
                let measured = a.read_rail_voltage(id).ok().map_or_else(|| "unavailable".into(), |v| format!("{v:.3} V"));
                self.emit(&format!(
                    "ASUS {} target {} V retained; board sensor {measured}.",
                    s.name,
                    s.current_text(),
                ));
            } else if asus_ring {
                let a = asus.as_ref().unwrap();
                let measured = a.read_vcore().ok().map_or_else(|| "unavailable".into(), |v| format!("{v:.3} V"));
                self.emit(&format!(
                    "ASUS Cache SVID target {} V retained. Shared Vcore sensor {measured}; this is not a separate ring-voltage measurement.",
                    s.current_text(),
                ));
            } else if verify && self.verify_against_rail(s, setting_before, vid_before, rail_before) == Some(false) {
                return Ok(fail(s, "request read back; Vcore response could not be verified (see Log).".into()));
            }
            let intel = self.cpu().is_some();
            s.last_result = Some(
                if intel && (s.require_read_back || s.group == SettingGroup::Voltages) { "read back" } else { "applied" }.into(),
            );
            if intel
                && s.group == SettingGroup::Voltages
                && !verify
                && !(asus_sa || asus_ecore || asus_ring)
            {
                let uncore = self.super_io().filter(|_| s.id == "uncore_off").and_then(|sio| {
                    native::sleep_ms(300);
                    sio.read_voltage(sio.uncore_channel()?)
                });
                match uncore {
                    Some(v) => self.emit(&format!("{}: register readback verified; the board now measures {v:.3} V.", s.name)),
                    None => self.emit(&format!("{}: register readback verified; actual rail voltage is unverified on this board.", s.name)),
                }
            }

            if s.id == "cpu_ratio" {
                self.check_effective_p_ratio(s, value.round() as i32);
            }
            Ok(true)
        })();
        match r {
            Ok(ok) => ok,
            Err(e) => {
                self.refresh_row(s);
                fail(s, format!("{e:#}"))
            }
        }
    }

    /// MSR 0x1AD reading back the new ratio does not prove the cores run at it: firmware can hold
    /// the running ratio below the table (seen on the MSI Z790 MPOWER, which kept x54 with the
    /// table, the mailbox ceiling and the OS request all at x55 and no limit reason set). Load the
    /// P-cores briefly, read the ratio they actually run at, and say so when it falls short.
    fn check_effective_p_ratio(&self, s: &mut Setting, requested: i32) {
        let Some(cpu) = self.cpu() else { return };
        let observed = {
            let stop = Arc::new(AtomicBool::new(false));
            // One busy thread: the highest bin is granted with few cores active, which is what
            // HWiNFO's maximum and the vendor tool's frequency readout show. An all-core load can
            // legitimately sit a bin lower and would report a working setting as capped.
            let threads: Vec<_> = (0..1)
                .map(|_| {
                    let stop = stop.clone();
                    std::thread::spawn(move || {
                        let mut x = 1.0001f64;
                        while !stop.load(Ordering::Relaxed) {
                            x = (x * 1.000001 + 1e-9).sqrt();
                        }
                        std::hint::black_box(x);
                    })
                })
                .collect();
            native::sleep_ms(250);
            let mut best = 0;
            for _ in 0..6 {
                best = best.max(cpu.read_max_current_p_ratio());
                native::sleep_ms(50);
            }
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
            best
        };
        if observed <= 0 {
            return;
        }
        if observed >= requested {
            self.emit(&format!("{}: the cores now reach x{observed} with one core loaded.", s.name));
            return;
        }
        s.last_result = Some(format!("set; CPU runs x{observed}"));
        self.emit(&format!(
            "{}: the turbo table and OC mailbox ceiling read back x{requested}, but the cores still reach only x{observed} with one core loaded. \
             The firmware is capping the running ratio below the table; this usually means the BIOS fixed the CPU ratio at boot. \
             Set the CPU ratio in the BIOS (or set it to Auto / dynamic there) to raise it.",
            s.name
        ));
    }

    /// The CPU accepting a voltage request does not prove the board acted on it. Compare the VID
    /// the CPU now asks for against the rail the Super I/O measures, and say so when they disagree.
    fn verify_against_rail(
        &self,
        s: &Setting,
        setting_before: Option<f64>,
        vid_before: Option<f64>,
        rail_before: Option<(f64, f64)>,
    ) -> Option<bool> {
        native::sleep_ms(300);
        let vid_after = self.sample_vid();
        let rail_after = self.sample_vcore(6);
        let (v0, v1, r0, r1) = (vid_before?, vid_after?, rail_before?, rail_after?);
        let d_vid = (v1 - v0) * 1000.0;
        let d_rail = (r1.0 - r0.0) * 1000.0;
        // For a fixed core override, compare the rail with the regulator target that was actually
        // changed. VID can move even during a no-op reconciliation because the mailbox and board
        // had previously been left out of sync. Offset rows still use the VID delta.
        let expected_mv = match (s.id == "core_v", setting_before, s.current) {
            (true, Some(old), Some(new)) => (new - old) * 1000.0,
            _ => d_vid,
        };
        if expected_mv.abs() < 5.0 {
            return Some(true); // target did not move: register readback is the verification
        }

        // A real change must be in the same direction as the request, clear of the rail's own
        // noise band, and a decent fraction of what was asked for. Magnitude alone is not enough:
        // idle Vcore wanders by tens of millivolts on its own. For small intentional steps (<15 mV,
        // e.g. 5 mV / 10 mV on a 1 mV Super I/O), keep the measured spread plus a 3 mV floor so
        // real small changes are not rejected by a 12 mV constant floor.
        let floor_mv = if expected_mv.abs() < 15.0 { 3.0 } else { 12.0 };
        let noise = (r0.1.max(r1.1) * 1000.0).max(floor_mv);
        let same_direction = sign(d_rail) == sign(expected_mv);
        let followed = same_direction && d_rail.abs() > noise && d_rail.abs() >= expected_mv.abs() * 0.35;

        if followed {
            self.emit(&format!(
                "{}: verified at the rail - target {expected_mv:+.0} mV, VID {d_vid:+.0} mV, measured Vcore {d_rail:+.0} mV (now {:.3} V).",
                s.name, r1.0
            ));
            self.core_voltage_ignored.store(false, Ordering::SeqCst);
            return Some(true);
        }
        // Arrow Lake's idle Vcore swings by hundreds of millivolts (648 mV of noise against a
        // 10 mV offset on the 270K Plus), so the board sensor cannot decide a small step either
        // way. There the CPU's own VID following the request is the answer; say which it was.
        let arrow_lake = self.cpu().is_some_and(|c| c.is_arrow_lake());
        let vid_followed = s.id != "core_v" && sign(d_vid) == sign(expected_mv) && d_vid.abs() >= expected_mv.abs() * 0.5;
        if arrow_lake && vid_followed && noise > expected_mv.abs() * 4.0 {
            self.emit(&format!(
                "{}: the CPU's VID moved {d_vid:+.0} mV as asked. The board's Vcore sensor is too noisy at idle ({noise:.0} mV) to show a step this size; check it under a steady load.",
                s.name
            ));
            self.core_voltage_ignored.store(false, Ordering::SeqCst);
            return None;
        }
        self.core_voltage_ignored.store(true, Ordering::SeqCst);
        self.emit(&format!(
            "{}: rail response unverified. The requested target moved {expected_mv:+.0} mV (VID {d_vid:+.0} mV), and measured Vcore moved {d_rail:+.0} mV \
             (now {:.3} V, noise threshold {noise:.0} mV). Load changes and monitor resolution can obscure the response; these samples do not establish the cause. \
             The programmed target remains changed. Check measured Vcore under a consistent load or restore the starting setting.",
            s.name, r1.0
        ));
        Some(false)
    }

    pub fn restore_all_defaults(&self) -> i32 {
        let turbo_changed = match (self.cpu(), self.startup_turbo.get()) {
            (Some(cpu), Some(startup)) => cpu.read_turbo_state().is_ok_and(|now| now != *startup),
            _ => false,
        };
        let candidates: Vec<String> = lock(&self.settings)
            .iter()
            .filter(|s| s.available && !s.read_only())
            // Per-core limits can change under an unchanged all-core ratio.
            .filter(|s| s.current != s.default_value || (s.id == "cpu_ratio" && turbo_changed))
            .map(|s| s.id.clone())
            .collect();
        candidates
            .iter()
            .filter(|id| !self.restore_default(id))
            .count() as i32
    }

    // ---------------------------------------------------------------- live
    pub fn read_live(&self) -> LiveStatus {
        let mut st = LiveStatus { bclk_mhz: self.last_bclk(), ..Default::default() };
        st.vcore_vrm = match self.asus_control() {
            Some(a) => a.read_vcore().ok(),
            None => self.super_io().and_then(|s| s.read_vcore()),
        };
        if let Some(cpu) = self.cpu() {
            st.package_temp_c = cpu.read_package_temperature().ok();
            if let Ok((ratio, vid)) = cpu.read_perf_status(cpu.first_p_thread()) {
                st.core_vid = Some(vid);
                let r = ratio.max(cpu.read_max_current_p_ratio());
                st.core_ratio = Some(r);
                st.core_mhz = Some(r as f64 * st.bclk_mhz.unwrap_or(100.0));
            }
            st.ring_ratio = Some(cpu.read_current_ring_ratio());
            st.mesh = cpu.is_hedt();
            st.e_core_ratio = cpu.read_max_current_e_ratio();
            if let Ok((j, wrap)) = cpu.read_package_energy() {
                st.package_watts = self.power_from_energy(j, wrap);
            }
        } else if let Some(amd) = self.amd() {
            st.package_temp_c = amd.read_temperature().map(|t| t.round_ties_even() as i32);
            let mhz = amd.read_max_core_mhz() * (st.bclk_mhz.unwrap_or(100.0) / 100.0);
            st.core_mhz = Some(mhz);
            st.core_ratio = Some((mhz / 100.0).round_ties_even() as i32);
            st.core_vid = amd.read_core_vid();
            if let Ok((j, wrap)) = amd.read_package_energy() {
                st.package_watts = self.power_from_energy(j, wrap);
            }
        }
        st
    }

    /// Lightweight live CPU package temperature (C), package power (W), and Vcore (V).
    /// Prefers measured VRM Vcore (ASUS EC or Super I/O) and falls back to CPU VID when no
    /// board rail monitor is available; the last value says which of the two it is.
    pub fn read_cpu_telemetry(&self) -> (Option<i32>, Option<f64>, Option<f64>, bool) {
        let vrm_vcore = match self.asus_control() {
            Some(a) => a.read_vcore().ok(),
            None => self.super_io().and_then(|s| s.read_vcore()),
        }
        .filter(|&v| v.is_finite() && v > 0.3 && v < 2.5);

        if let Some(cpu) = self.cpu() {
            let temp = cpu.read_package_temperature().ok();
            let watts = cpu.read_package_energy().ok().and_then(|(j, wrap)| self.power_from_energy(j, wrap));
            let vcore = vrm_vcore.or_else(|| {
                cpu.read_perf_status(cpu.first_p_thread())
                    .ok()
                    .map(|(_, vid)| vid)
                    .filter(|&v| v.is_finite() && v > 0.3 && v < 2.5)
            });
            return (temp, watts, vcore, vrm_vcore.is_none());
        }
        if let Some(amd) = self.amd() {
            let temp = amd.read_temperature().map(|t| t.round_ties_even() as i32);
            let watts = amd.read_package_energy().ok().and_then(|(j, wrap)| self.power_from_energy(j, wrap));
            let vcore = vrm_vcore.or_else(|| amd.read_core_vid().filter(|&v| v.is_finite() && v > 0.3 && v < 2.5));
            return (temp, watts, vcore, vrm_vcore.is_none());
        }
        (None, None, vrm_vcore, false)
    }

    /// Package power from two RAPL energy counter samples; the first call only primes the counter.
    /// `wrap` is the energy the 32-bit counter wraps at, which follows the CPU's own energy unit.
    fn power_from_energy(&self, joules: f64, wrap: f64) -> Option<f64> {
        let now = Instant::now();
        let mut e = lock(&self.energy);
        if let Some(at) = e.1 {
            let dt = (now - at).as_secs_f64();
            if dt <= 0.2 {
                // Keep the earlier baseline so back-to-back reads never starve the delta.
                return None;
            }
            let de = energy_delta(e.0, joules, wrap);
            *e = (joules, Some(now));
            return Some(de / dt);
        }
        *e = (joules, Some(now));
        None
    }

    /// Blocking measurement; call from a background thread. See [`Ctx::measure_bclk`].
    pub fn measure_bclk(&self) -> Option<f64> {
        if let Some(ctl) = self.bclk_control.get().filter(|c| c.is_oc_mailbox()) {
            if let Ok(Some(mhz)) = ctl.read_target_mhz() {
                *lock(&self.ctx.last_bclk) = Some(mhz);
                return Some(mhz);
            }
        }
        self.ctx.measure_bclk()
    }
}

/// Joules between two readings of a 32-bit RAPL counter that wraps at `wrap` joules: 2^32 of the
/// CPU's energy unit, so 65536 J at AMD's (and some Intel parts') 1/65536 J, 262144 J at Raptor
/// Lake's 1/16384 J. A wrap assumed at 65536 J there made one sample after it 196608 J too low.
pub(crate) fn energy_delta(before: f64, after: f64, wrap: f64) -> f64 {
    let de = after - before;
    if de < 0.0 { de + wrap } else { de }
}

fn sign(v: f64) -> i32 {
    if v > 0.0 {
        1
    } else if v < 0.0 {
        -1
    } else {
        0
    }
}

fn read_curve_optimizer_with(amd: &AmdCpu, ctx: &Ctx, smu_available: bool, core: &AmdCore) -> Option<i32> {
    if !smu_available {
        return None;
    }
    let smu = amd.smu();
    let m = if smu.messages().has_curve_optimizer_readback() { smu.read_curve_optimizer(core.ccd, core.core_in_ccd) } else { None };
    if m.is_some() {
        return m;
    }
    lock(&ctx.last_co).get(&core.index).copied()
}

use core_voltage_recovery::{
    clear_msi_core_override, restore_msi_richtek_core_default, write_msi_core_override, write_msi_richtek_core_override,
};

/// Inert construction for tests: no SMBIOS read, no driver, no detection. The setters stand in
/// for the reflection the .NET tests used to populate a model without its production constructor.
#[cfg(test)]
impl HardwareModel {
    pub(crate) fn for_test(smbios: SmbiosInfo) -> Self {
        Self::with_smbios(smbios)
    }
    pub(crate) fn set_driver_for_test(&self, d: Arc<dyn KernelDriver>) {
        let _ = self.driver.set(d);
    }
    pub(crate) fn set_cpu_for_test(&self, c: Arc<IntelCpu>) {
        let _ = self.ctx.cpu.set(c);
    }
    pub(crate) fn set_super_io_for_test(&self, s: Arc<SuperIo>) {
        let _ = self.super_io.set(s);
    }
    pub(crate) fn set_mailbox_available_for_test(&self, v: bool) {
        self.mailbox_available.store(v, Ordering::SeqCst);
    }
    pub(crate) fn set_voltage_access_restriction_for_test(&self, v: Option<String>) {
        *lock(&self.voltage_access_restriction) = v;
    }
    /// Runs the production Intel row builder and returns its rows without installing them.
    pub(crate) fn build_intel_settings_for_test(&self) -> Vec<Setting> {
        let mut rows = Vec::new();
        self.build_intel_settings(&mut rows);
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn model() -> HardwareModel {
        HardwareModel::for_test(SmbiosInfo::default())
    }

    fn ratio_row() -> Setting {
        let mut s = Setting::new("cpu_ratio", "P", SettingGroup::Clocks);
        s.min = 8.0;
        s.max = 120.0;
        s
    }

    #[test]
    fn non_finite_input_rejected() {
        let s = Setting::new("x", "x", SettingGroup::Clocks);
        assert!(s.try_parse("NaN").is_none() && s.try_parse("Infinity").is_none() && s.try_parse("1e999").is_none());
    }

    #[test]
    fn failed_readback_sets_error_and_a_retry_clears_it() {
        let hardware = Arc::new(AtomicU64::new(55f64.to_bits()));
        let ignore = Arc::new(AtomicBool::new(true));
        let mut s = ratio_row();
        s.require_read_back = true;
        let h = hardware.clone();
        s.read = Arc::new(move || Ok(Some(f64::from_bits(h.load(Ordering::SeqCst)))));
        let (h, i) = (hardware.clone(), ignore.clone());
        s.write = Some(Arc::new(move |v| {
            if !i.load(Ordering::SeqCst) {
                h.store(v.to_bits(), Ordering::SeqCst);
            }
            Ok(())
        }));
        let hw = model();
        hw.settings().push(s);
        assert!(!hw.apply("cpu_ratio", 54.0) && hw.setting("cpu_ratio").unwrap().last_error.is_some(), "Ignored request reported success");
        ignore.store(false, Ordering::SeqCst);
        let ok = hw.apply("cpu_ratio", 54.0);
        let row = hw.setting("cpu_ratio").unwrap();
        assert!(ok && row.last_error.is_none() && row.current == Some(54.0), "Retry didn't recover");
    }

    #[test]
    fn the_value_a_row_shows_at_its_bound_is_accepted() {
        // PL1 left "unlimited" by the BIOS is 4095.875 W and shows as "4096".
        let written = Arc::new(AtomicU64::new(0));
        let mut s = Setting::new("pl1", "Power Limit 1 (PL1)", SettingGroup::Power);
        s.unit = "W".into();
        s.min = 10.0;
        s.max = 4095.875;
        s.decimals = 0;
        let w = written.clone();
        s.read = Arc::new(move || Ok(Some(f64::from_bits(w.load(Ordering::SeqCst)))));
        let w = written.clone();
        s.write = Some(Arc::new(move |v| {
            w.store(v.to_bits(), Ordering::SeqCst);
            Ok(())
        }));
        let hw = model();
        hw.settings().push(s);
        assert!(hw.apply("pl1", 4096.0), "{:?}", hw.setting("pl1").unwrap().last_error);
        assert_eq!(f64::from_bits(written.load(Ordering::SeqCst)), 4095.875);
        assert!(!hw.apply("pl1", 4097.0), "a whole step past the bound must still be refused");
    }

    #[test]
    fn fractional_ratios_do_not_silently_round() {
        let wrote = Arc::new(AtomicBool::new(false));
        let mut s = ratio_row();
        let w = wrote.clone();
        s.write = Some(Arc::new(move |_| {
            w.store(true, Ordering::SeqCst);
            Ok(())
        }));
        let hw = model();
        hw.settings().push(s);
        assert!(!hw.apply("cpu_ratio", 54.5) && !wrote.load(Ordering::SeqCst), "Fractional ratio written");
    }

    #[test]
    fn failed_refresh_cannot_verify_against_stale_cached_data() {
        let mut s = ratio_row();
        s.current = Some(55.0);
        s.require_read_back = true;
        s.write = Some(Arc::new(|_| Ok(())));
        s.read = Arc::new(|| bail!("read failed"));
        let hw = model();
        hw.settings().push(s);
        assert!(!hw.apply("cpu_ratio", 55.0) && hw.setting("cpu_ratio").unwrap().current.is_none(), "Stale cached value verified a failed read");
    }

    /// An offset row the BIOS left at -50 mV, recording every value written to it.
    fn offset_row(written: &Arc<std::sync::Mutex<Vec<f64>>>) -> Setting {
        let mut o = Setting::new(
            "core_off",
            "CPU Core Voltage Offset",
            SettingGroup::Voltages,
        );
        o.unit = "mV".into();
        o.min = -500.0;
        o.max = 500.0;
        o.current = Some(-50.0);
        o.default_value = Some(-50.0);
        let (w, r) = (written.clone(), written.clone());
        o.read = Arc::new(move || Ok(Some(lock(&r).last().copied().unwrap_or(-50.0))));
        o.write = Some(Arc::new(move |v| {
            lock(&w).push(v);
            Ok(())
        }));
        o
    }

    #[test]
    fn zero_on_an_offset_row_is_zero_millivolts_not_the_start_up_value() {
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hw = model();
        hw.settings().push(offset_row(&written));
        assert!(
            hw.apply("core_off", 0.0),
            "{:?}",
            hw.setting("core_off").unwrap().last_error
        );
        assert_eq!(
            *lock(&written),
            vec![0.0],
            "0 mV must be written, not the BIOS's -50 mV"
        );
        assert_eq!(hw.setting("core_off").unwrap().current, Some(0.0));
        // Reset to Default still puts back what the BIOS set.
        assert!(hw.restore_default("core_off"));
        assert_eq!(*lock(&written), vec![0.0, -50.0]);
        assert_eq!(hw.restore_all_defaults(), 0);
    }

    #[test]
    fn zero_still_restores_on_a_row_that_cannot_be_zero() {
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut s = ratio_row();
        s.current = Some(50.0);
        s.default_value = Some(55.0);
        let w = written.clone();
        s.write = Some(Arc::new(move |v| {
            lock(&w).push(v);
            Ok(())
        }));
        let hw = model();
        hw.settings().push(s);
        assert!(hw.apply("cpu_ratio", 0.0));
        assert_eq!(*lock(&written), vec![55.0]);
    }

    #[test]
    fn energy_wraps_at_the_cpus_own_unit() {
        // Raptor Lake: 1/16384 J, so the 32-bit counter wraps at 262144 J.
        let wrap = 4294967296.0 / 16384.0;
        assert_eq!(energy_delta(262_000.0, 56.0, wrap), 200.0);
        assert_eq!(energy_delta(10.0, 30.0, wrap), 20.0);
        // AMD: 1/65536 J, 65536 J.
        assert_eq!(energy_delta(65_500.0, 4.0, 65536.0), 40.0);
    }

    #[test]
    fn rapid_energy_polls_do_not_starve_power_baseline() {
        let hw = model();
        assert_eq!(hw.power_from_energy(100.0, 65536.0), None);
        // A second read within 200 ms must return None without clobbering the baseline.
        assert_eq!(hw.power_from_energy(105.0, 65536.0), None);
        // Backdate the stored baseline by 1 second; the next read should use the original 100.0 J.
        {
            let mut e = lock(&hw.energy);
            e.1 = Some(Instant::now() - std::time::Duration::from_secs(1));
        }
        let watts = hw.power_from_energy(150.0, 65536.0).expect("power after 1s");
        assert!((watts - 50.0).abs() < 2.0, "expected ~50 W, got {watts}");
    }

    #[test]
    fn reset_reports_failure_instead_of_unconditional_success() {
        let mut s = ratio_row();
        s.current = Some(54.0);
        s.default_value = Some(55.0);
        s.require_read_back = true;
        s.write = Some(Arc::new(|_| Ok(())));
        s.read = Arc::new(|| Ok(Some(54.0)));
        let hw = model();
        hw.settings().push(s);
        assert_eq!(hw.restore_all_defaults(), 1, "Reset suppressed failure");
    }

    #[test]
    fn refresh_all_preserves_prepopulated_baseline_defaults() {
        let mut s = Setting::new("bclk", "Base Clock", SettingGroup::Clocks);
        s.default_value = Some(100.0);
        s.available = true;
        s.read = Arc::new(|| Ok(None));
        let hw = model();
        hw.settings().push(s);
        hw.refresh_all(true);
        assert_eq!(hw.setting("bclk").unwrap().default_value, Some(100.0));
    }

    #[test]
    fn restore_readback_accepts_half_step_rounding() {
        let mut s = Setting::new("vr_sa", "VCCSA", SettingGroup::Board);
        s.decimals = 3;
        s.min = 0.6;
        s.max = 1.6;
        s.current = Some(1.250);
        s.default_value = Some(1.200);
        s.require_read_back = true;
        s.write = Some(Arc::new(|_| Ok(())));
        s.restore_default = Some(Arc::new(|| Ok(())));
        s.read = Arc::new(|| Ok(Some(1.2004)));
        let hw = model();
        hw.settings().push(s);
        assert!(hw.restore_default("vr_sa"));
    }

    #[test]
    fn disabled_ecore_ratio_is_visible_read_only_and_refuses_writes() {
        use crate::hw::intel_cpu::{IntelPlatform, LogicalCpu};
        use crate::hw::KernelDriver;
        use std::any::Any;
        struct StubMsrDriver(u64);
        impl KernelDriver for StubMsrDriver {
            fn name(&self) -> String { "stub".into() }
            fn is_open(&self) -> bool { true }
            fn read_msr(&self, msr: u32, _cpu: i32) -> Option<u64> {
                match msr {
                    IntelCpu::MSR_ATOM_TURBO_RATIO_LIMIT => Some(self.0),
                    IntelCpu::MSR_TURBO_RATIO_LIMIT => Some(0x39),
                    IntelCpu::MSR_UNCORE_RATIO_LIMIT => Some(0x3232),
                    _ => None,
                }
            }
            fn write_msr(&self, _msr: u32, _v: u64, _cpu: i32) -> bool { false }
            fn read_io_port_byte(&self, _p: u16) -> Result<u8> { bail!("unused") }
            fn read_io_port_word(&self, _p: u16) -> Result<u16> { bail!("unused") }
            fn read_io_port_dword(&self, _p: u16) -> Result<u32> { bail!("unused") }
            fn write_io_port_byte(&self, _p: u16, _v: u8) -> Result<()> { bail!("unused") }
            fn write_io_port_word(&self, _p: u16, _v: u16) -> Result<()> { bail!("unused") }
            fn write_io_port_dword(&self, _p: u16, _v: u32) -> Result<()> { bail!("unused") }
            fn read_pci_config(&self, _b: u8, _d: u8, _f: u8, _o: u16) -> Option<u32> { None }
            fn write_pci_config(&self, _b: u8, _d: u8, _f: u8, _o: u16, _v: u32) -> bool { false }
            fn as_any(&self) -> &dyn Any { self }
        }

        // E-cores disabled (0 E-cores in topology), stored MSR 0x650 = 45
        let drv: Arc<dyn KernelDriver> = Arc::new(StubMsrDriver(45));
        let topo = vec![LogicalCpu::new(0, 0, 0, true), LogicalCpu::new(1, 1, 0, true)];
        let cpu = Arc::new(IntelCpu::with_topology(drv, topo).unwrap().on_platform_for_test(IntelPlatform::Lga1700));
        let hw = model();
        let _ = hw.ctx.cpu.set(cpu);
        let mut rows = Vec::new();
        hw.build_intel_settings(&mut rows);
        *hw.settings() = rows;
        hw.refresh_all(true);

        let ecore = hw.setting("ecore_ratio").expect("ecore_ratio row");
        assert!(ecore.available, "E-Core Ratio should stay visible when E-cores are disabled");
        assert!(ecore.read_only(), "E-Core Ratio should be read-only when E-cores are disabled");
        assert!(ecore.is_disabled(), "E-Core Ratio should be marked disabled");
        assert_eq!(ecore.disabled_label.as_deref(), Some("E-cores disabled"));
        assert_eq!(ecore.current, Some(45.0));
        assert!(!hw.apply("ecore_ratio", 44.0));
        assert_eq!(hw.setting("ecore_ratio").unwrap().last_error.as_deref(), Some("E-cores disabled."));

        // E-cores enabled (1 P-core + 1 E-core) -> writable and not disabled
        let drv_on: Arc<dyn KernelDriver> = Arc::new(StubMsrDriver(45));
        let topo_on = vec![LogicalCpu::new(0, 0, 0, true), LogicalCpu::new(1, 8, 4, false)];
        let cpu_on = Arc::new(IntelCpu::with_topology(drv_on, topo_on).unwrap().on_platform_for_test(IntelPlatform::Lga1700));
        let hw_on = model();
        let _ = hw_on.ctx.cpu.set(cpu_on);
        let mut rows_on = Vec::new();
        hw_on.build_intel_settings(&mut rows_on);
        *hw_on.settings() = rows_on;
        let ecore_on = hw_on.setting("ecore_ratio").expect("ecore_ratio row");
        assert!(ecore_on.available);
        assert!(!ecore_on.read_only());
        assert!(!ecore_on.is_disabled());
        assert_eq!(ecore_on.disabled_label, None);
    }

    /// Core X on an MSI board, from the registers of an i9-10900X on an X299 PRO: core voltage is
    /// offered without MSI's Z790 regulator, the uncore gets the one control it takes, and
    /// Reset puts back a turbo table that one number does not describe.
    #[test]
    fn core_x_rows_write_and_reset_to_what_the_bios_left() {
        use crate::hw::intel_cpu::fakes::FakeDriver;
        use crate::hw::intel_cpu::{IntelPlatform, LogicalCpu};
        const TABLE: u64 = 0x2B2B_2B2B_2B2B_2E2F;
        const UNCORE: u32 = 0x0CC0_0000;
        let d = FakeDriver::new();
        {
            let mut s = d.state();
            s.registers.insert(IntelCpu::MSR_TURBO_RATIO_LIMIT, TABLE);
            s.registers.insert(IntelCpu::MSR_UNCORE_RATIO_LIMIT, 0x0718);
            s.domains.insert(OcMailbox::DOMAIN_UNCORE, UNCORE);
        }
        let topology = vec![LogicalCpu::new(0, 0, 0, true), LogicalCpu::new(1, 1, 0, true), LogicalCpu::new(2, 4, 2, true)];
        let cpu = Arc::new(IntelCpu::with_topology(d.clone(), topology).unwrap().on_platform_for_test(IntelPlatform::Lga2066));
        let hw = HardwareModel::with_smbios(SmbiosInfo {
            board_manufacturer: "Micro-Star International Co., Ltd.".into(),
            board_product: "X299 PRO (MS-7B94)".into(),
            ..Default::default()
        });
        let _ = hw.startup_turbo.set(cpu.read_turbo_state().unwrap());
        let _ = hw.ctx.cpu.set(cpu);
        hw.mailbox_available.store(true, Ordering::SeqCst);
        let mut rows = Vec::new();
        hw.build_intel_settings(&mut rows);
        *hw.settings() = rows;
        hw.refresh_all(true);

        for missing in ["ecore_ratio", "ecore_v", "sa_v", "gt_v", "uncore_v"] {
            assert!(hw.setting(missing).is_none(), "{missing} does not exist on Core X");
        }
        let core_v = hw.setting("core_v").unwrap();
        assert!(core_v.available && !core_v.read_only(), "core voltage waits for a regulator this board does not have");
        assert_eq!(hw.setting("ring_ratio").unwrap().name, "Mesh Ratio");
        assert_eq!(hw.setting("uncore_off").unwrap().current, Some(100.0));

        assert!(hw.apply("uncore_off", 116.0) && hw.restore_default("uncore_off"));
        assert_eq!(d.state().domains[&OcMailbox::DOMAIN_UNCORE], UNCORE);

        // A fixed voltage is what was typed, not that plus the offset; Reset brings neither back.
        assert!(hw.apply("core_off", -20.0) && hw.apply("core_v", 1.2));
        let fixed = OcMailbox::decode(d.state().domains[&OcMailbox::DOMAIN_CORE]);
        assert!(fixed.override_mode && fixed.offset_volts == 0.0, "the offset is still on top: {fixed}");
        assert!(hw.restore_default("core_v"));
        assert_eq!(d.state().domains[&OcMailbox::DOMAIN_CORE], 0);

        assert!(hw.apply("cpu_ratio", 41.0));
        assert_eq!(d.state().registers[&IntelCpu::MSR_TURBO_RATIO_LIMIT], 0x2929_2929_2929_2929);
        assert!(hw.restore_default("cpu_ratio"));
        assert_eq!(d.state().registers[&IntelCpu::MSR_TURBO_RATIO_LIMIT], TABLE);
    }
}
