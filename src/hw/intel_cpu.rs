//! Intel hybrid CPU access through MSRs: Alder Lake / Raptor Lake (LGA1700) and Arrow Lake
//! (LGA1851).

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use anyhow::{Result, anyhow, bail};

use super::KernelDriver;
use super::native::{self, cpuid};
use super::oc_mailbox::OcMailbox;

/// The current CPU's L2 sharing group: its x2APIC ID with the bits that address CPUs sharing the
/// same L2 cache shifted out (CPUID leaf 4 sub-leaf for the level-2 cache, EAX bits 25:14).
fn l2_cluster_key() -> u32 {
    let (_, _, _, apic) = cpuid(0xB, 0);
    for sub in 0..8 {
        let (eax, _, _, _) = cpuid(4, sub);
        if eax & 0x1F == 0 {
            break;
        }
        if (eax >> 5) & 7 == 2 {
            let sharing = ((eax >> 14) & 0xFFF) + 1;
            let shift = 32 - (sharing - 1).leading_zeros();
            return apic >> shift;
        }
    }
    apic >> 3
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogicalCpu {
    pub index: i32,
    pub apic_id: u32,
    pub core_id: i32,
    pub is_p_core: bool,
}

impl LogicalCpu {
    pub fn new(index: i32, apic_id: u32, core_id: i32, is_p_core: bool) -> Self {
        Self { index, apic_id, core_id, is_p_core }
    }
}

/// The package power-limit register decoded (the C# value tuple
/// `(pl1, pl2, locked, pl1Enabled, pl2Enabled)`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PackagePowerLimits {
    pub pl1: f64,
    pub pl2: f64,
    pub locked: bool,
    pub pl1_enabled: bool,
    pub pl2_enabled: bool,
    /// How long the CPU averages package power over before PL1 holds it back, in seconds.
    pub pl1_seconds: f64,
}

/// Which desktop socket a CPU model belongs to. The tuning paths were validated socket by socket,
/// so the model decides what is offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntelPlatform {
    /// 12th-14th Gen desktop: Alder Lake-S and Raptor Lake-S.
    Lga1700,
    /// Core Ultra 200S and 200S Plus desktop: Arrow Lake-S.
    Lga1851,
    /// Core X high-end desktop: Skylake-X and Cascade Lake-X (X299). One kind of core, a mesh in
    /// place of the ring, and voltage regulators inside the CPU.
    Lga2066,
    /// A hybrid laptop part (Alder/Raptor/Meteor/Arrow Lake-H/P/U). Same registers, no desktop
    /// board tuning, and the BIOS usually locks it.
    Mobile,
    Unknown,
}

impl IntelPlatform {
    pub fn socket(self) -> &'static str {
        match self {
            IntelPlatform::Lga1700 => "LGA1700",
            IntelPlatform::Lga1851 => "LGA1851",
            IntelPlatform::Lga2066 => "LGA2066",
            IntelPlatform::Mobile => "mobile",
            IntelPlatform::Unknown => "unknown",
        }
    }
}

/// MSR 0x1AD and each physical core's own ratio limit, by its first logical CPU.
#[derive(Clone, Debug, PartialEq)]
pub struct TurboState {
    pub table: u64,
    /// The core domain's own ratio in the OC mailbox, where the CPU reports one.
    pub domain_ratio: Option<i32>,
    pub ceilings: Vec<(i32, Option<i32>)>,
}

/// The turbo table with just enough of it raised for `limits` to be reachable: nothing where its
/// highest entry already covers them, else the groups that the cores above it can be active in.
fn raise_turbo_groups(table: &[i32], cores: &[i32], limits: &[i32]) -> Vec<i32> {
    let highest = table.iter().copied().max().unwrap_or(0);
    let top = limits.iter().copied().max().unwrap_or(0);
    let above = limits.iter().filter(|&&r| r > highest).count() as i32;
    let mut smaller_group = 0;
    table
        .iter()
        .zip(cores)
        .map(|(&ratio, &count)| {
            let needed = above > smaller_group;
            smaller_group = count;
            if needed { top } else { ratio }
        })
        .collect()
}

/// Family 6 model to generation name and platform. `brand` tells the Arrow Lake refresh apart,
/// which keeps the model number.
pub fn identify_model(model: i32, brand: &str) -> (String, IntelPlatform) {
    use IntelPlatform::*;
    let (name, platform) = match model {
        0x97 => ("12th Gen (Alder Lake-S)", Lga1700),
        0x9A => ("12th Gen (Alder Lake-P)", Mobile),
        0xB7 => ("13th/14th Gen (Raptor Lake-S)", Lga1700),
        0xBF => ("13th/14th Gen (Raptor Lake-S, Alder Lake die)", Lga1700),
        0xBA => ("13th Gen (Raptor Lake-P)", Mobile),
        0xAA | 0xAC => ("Core Ultra Series 1 (Meteor Lake)", Mobile),
        0xC6 if brand.contains(" Plus") => ("Core Ultra 200S Plus (Arrow Lake-S Refresh)", Lga1851),
        0xC6 => ("Core Ultra 200S (Arrow Lake-S)", Lga1851),
        0xC5 => ("Core Ultra 200H/HX (Arrow Lake-H)", Mobile),
        0xB5 => ("Core Ultra 200U (Arrow Lake-U)", Mobile),
        // 0x55 is also every Xeon Scalable and Xeon W of these generations, whose multipliers are
        // locked and whose boards are not these; only the Core parts are the X299 desktop ones.
        0x55 if brand.contains("Core(TM) i9-109") => ("Core X 10000 Series (Cascade Lake-X)", Lga2066),
        0x55 if brand.contains("Core(TM) i") => ("Core X 7000/9000 Series (Skylake-X)", Lga2066),
        _ => return (format!("Family 6 Model 0x{model:02X}"), Unknown),
    };
    (name.to_string(), platform)
}

/// Intel hybrid CPU access through MSRs (LGA1700 and LGA1851).
/// Nothing here is board specific: everything talks to the CPU itself.
pub struct IntelCpu {
    drv: Arc<dyn KernelDriver>,

    brand_string: String,
    family: i32,
    model: i32,
    stepping: i32,
    is_hybrid: bool,
    hypervisor_present: bool,
    logical_cpus: Vec<LogicalCpu>,
    /// E-core clusters, worked out once on first use (CPUID on each E-core; never changes).
    e_clusters: OnceLock<Vec<Vec<i32>>>,
    /// MSR_RAPL_POWER_UNIT (0x606), invariant across a boot.
    rapl_power_unit: OnceLock<u64>,
    p_core_count: i32,
    e_core_count: i32,
    first_p_thread: i32,
    first_e_thread: i32,
    generation: String,
    platform: IntelPlatform,
    mailbox: OcMailbox,

    base_ratio: i32,
    min_ratio: i32,
    ratio_limits_programmable: bool,
    tdp_programmable: bool,
    tj_max: i32,
    microcode_revision: u32,
}

impl IntelCpu {
    pub const MSR_PLATFORM_INFO: u32 = 0xCE;
    pub const MSR_IA32_BIOS_SIGN_ID: u32 = 0x8B;
    pub const MSR_FLEX_RATIO: u32 = 0x194;
    pub const MSR_IA32_PERF_STATUS: u32 = 0x198;
    pub const MSR_IA32_PERF_CTL: u32 = 0x199;
    pub const MSR_IA32_THERM_STATUS: u32 = 0x19C;
    pub const MSR_TEMPERATURE_TARGET: u32 = 0x1A2;
    pub const MSR_TURBO_RATIO_LIMIT: u32 = 0x1AD;
    pub const MSR_TURBO_RATIO_LIMIT_CORES: u32 = 0x1AE;
    pub const MSR_IA32_PACKAGE_THERM_STATUS: u32 = 0x1B1;
    pub const MSR_RAPL_POWER_UNIT: u32 = 0x606;
    pub const MSR_PKG_POWER_LIMIT: u32 = 0x610;
    pub const MSR_PKG_ENERGY_STATUS: u32 = 0x611;
    pub const MSR_UNCORE_RATIO_LIMIT: u32 = 0x620;
    pub const MSR_UNCORE_PERF_STATUS: u32 = 0x621;
    pub const MSR_ATOM_TURBO_RATIO_LIMIT: u32 = 0x650;
    pub const MSR_ATOM_TURBO_RATIO_LIMIT_CORES: u32 = 0x651;

    pub fn new(driver: Arc<dyn KernelDriver>) -> Result<Self> {
        let (_, ebx, ecx, edx) = cpuid(0, 0);
        let vendor: Vec<u8> = [ebx, edx, ecx].iter().flat_map(|word| word.to_le_bytes()).collect();
        if vendor != b"GenuineIntel" {
            bail!("Not an Intel CPU ({}).", String::from_utf8_lossy(&vendor));
        }
        let topology = Self::enumerate_topology()?;
        Self::with_topology(driver, topology)
    }

    /// The C# `internal IntelCpu(IKernelDriver, IReadOnlyList<LogicalCpu>)` constructor, used
    /// with a fixed topology by the tests.
    pub fn with_topology(driver: Arc<dyn KernelDriver>, topology: Vec<LogicalCpu>) -> Result<Self> {
        let drv = driver;
        let brand_string = Self::read_brand_string();
        let (l1_eax, _, l1_ecx, _) = cpuid(1, 0);
        let hypervisor_present = (l1_ecx & (1u32 << 31)) != 0;
        let mut family = ((l1_eax >> 8) & 0xF) as i32;
        let mut model = ((l1_eax >> 4) & 0xF) as i32;
        let ext_family = ((l1_eax >> 20) & 0xFF) as i32;
        let ext_model = ((l1_eax >> 16) & 0xF) as i32;
        if family == 0xF {
            family += ext_family;
        }
        if family == 6 || family == 0xF {
            model |= ext_model << 4;
        }
        let stepping = (l1_eax & 0xF) as i32;

        let (_, _, _, l7_edx) = cpuid(7, 0);
        let is_hybrid = ((l7_edx >> 15) & 1) == 1;

        let (generation, platform) =
            if family == 6 { identify_model(model, &brand_string) } else { (format!("Family {family:X}h Model 0x{model:02X}"), IntelPlatform::Unknown) };

        let logical_cpus = topology;
        let p_core_count =
            logical_cpus.iter().filter(|c| c.is_p_core).map(|c| c.core_id).collect::<HashSet<_>>().len() as i32;
        let e_core_count =
            logical_cpus.iter().filter(|c| !c.is_p_core).map(|c| c.core_id).collect::<HashSet<_>>().len() as i32;
        let first_p_thread = logical_cpus.iter().find(|c| c.is_p_core).map(|c| c.index).unwrap_or(0);
        let first_e_thread = logical_cpus.iter().find(|c| !c.is_p_core).map(|c| c.index).unwrap_or(-1);

        // Intel documents the loaded microcode revision in the high dword of
        // IA32_BIOS_SIGN_ID after CPUID leaf 1 has serialised the update signature.
        let microcode_revision = native::run_on_cpu(first_p_thread, || {
            drv.write_msr(Self::MSR_IA32_BIOS_SIGN_ID, 0, first_p_thread);
            let _ = cpuid(1, 0);
            match drv.read_msr(Self::MSR_IA32_BIOS_SIGN_ID, first_p_thread) {
                Some(signature) => (signature >> 32) as u32,
                None => 0,
            }
        })?;

        let mailbox = OcMailbox::new(drv.clone(), first_p_thread);

        let (mut base_ratio, mut min_ratio, mut ratio_limits_programmable, mut tdp_programmable) = (0, 0, false, false);
        if let Some(pi) = drv.read_msr(Self::MSR_PLATFORM_INFO, first_p_thread) {
            base_ratio = ((pi >> 8) & 0xFF) as i32;
            min_ratio = ((pi >> 40) & 0xFF) as i32;
            ratio_limits_programmable = ((pi >> 28) & 1) == 1;
            tdp_programmable = ((pi >> 29) & 1) == 1;
        }
        let mut tj_max = match drv.read_msr(Self::MSR_TEMPERATURE_TARGET, first_p_thread) {
            Some(tt) => ((tt >> 16) & 0xFF) as i32,
            None => 100,
        };
        if tj_max == 0 {
            tj_max = 100;
        }

        Ok(Self {
            drv,
            brand_string,
            family,
            model,
            stepping,
            is_hybrid,
            hypervisor_present,
            logical_cpus,
            e_clusters: OnceLock::new(),
            rapl_power_unit: OnceLock::new(),
            p_core_count,
            e_core_count,
            first_p_thread,
            first_e_thread,
            generation,
            platform,
            mailbox,
            base_ratio,
            min_ratio,
            ratio_limits_programmable,
            tdp_programmable,
            tj_max,
            microcode_revision,
        })
    }

    /// Test seam for the C# model tests, which build an uninitialised `IntelCpu` and set only
    /// `_drv` and `Mailbox` (CPU 0): no CPUID, topology, thread pinning or MSR access here.
    /// Every other field keeps its zero/empty value.
    #[cfg(test)]
    pub(crate) fn with_driver_only_for_test(driver: Arc<dyn KernelDriver>) -> Self {
        Self {
            mailbox: OcMailbox::new(driver.clone(), 0),
            drv: driver,
            brand_string: String::new(),
            family: 0,
            model: 0,
            stepping: 0,
            is_hybrid: false,
            hypervisor_present: false,
            logical_cpus: Vec::new(),
            e_clusters: OnceLock::new(),
            rapl_power_unit: OnceLock::new(),
            p_core_count: 0,
            e_core_count: 0,
            first_p_thread: 0,
            first_e_thread: 0,
            generation: String::new(),
            platform: IntelPlatform::Unknown,
            base_ratio: 0,
            min_ratio: 0,
            ratio_limits_programmable: false,
            tdp_programmable: false,
            tj_max: 0,
            microcode_revision: 0,
        }
    }

    /// This CPU as another platform, so a test does not depend on the machine it runs on.
    #[cfg(test)]
    pub(crate) fn on_platform_for_test(mut self, platform: IntelPlatform) -> Self {
        self.platform = platform;
        self
    }

    // ------------------------------------------------------------- properties
    pub fn brand_string(&self) -> &str {
        &self.brand_string
    }
    pub fn family(&self) -> i32 {
        self.family
    }
    pub fn model(&self) -> i32 {
        self.model
    }
    pub fn stepping(&self) -> i32 {
        self.stepping
    }
    pub fn is_hybrid(&self) -> bool {
        self.is_hybrid
    }
    pub fn hypervisor_present(&self) -> bool {
        self.hypervisor_present
    }
    pub fn logical_cpus(&self) -> &[LogicalCpu] {
        &self.logical_cpus
    }
    pub fn p_core_count(&self) -> i32 {
        self.p_core_count
    }
    pub fn e_core_count(&self) -> i32 {
        self.e_core_count
    }
    /// True when at least one E-core is active in the current OS topology.
    pub fn e_cores_enabled(&self) -> bool {
        self.e_core_count > 0
    }
    /// True when this CPU has E-cores (either active now or disabled in the BIOS).
    pub fn has_e_core_support(&self) -> bool {
        self.e_core_count > 0
            || self.is_hybrid
            || matches!(self.model, 0xB7 | 0xC6)
            || self.read_e_core_all_core_ratio().is_ok_and(|r| r > 0)
    }
    /// True when an E-core-capable CPU booted with all E-cores disabled in the BIOS.
    pub fn e_cores_disabled(&self) -> bool {
        !self.e_cores_enabled() && self.has_e_core_support()
    }
    pub fn first_p_thread(&self) -> i32 {
        self.first_p_thread
    }
    pub fn first_e_thread(&self) -> i32 {
        self.first_e_thread
    }
    pub fn generation(&self) -> &str {
        &self.generation
    }
    pub fn is_lga1700_family(&self) -> bool {
        self.platform == IntelPlatform::Lga1700
    }
    /// A desktop socket this was validated on: LGA1700, LGA1851 or LGA2066.
    pub fn is_known_desktop(&self) -> bool {
        matches!(self.platform, IntelPlatform::Lga1700 | IntelPlatform::Lga1851 | IntelPlatform::Lga2066)
    }
    /// Skylake-X / Cascade Lake-X on LGA2066.
    pub fn is_hedt(&self) -> bool {
        self.platform == IntelPlatform::Lga2066
    }
    pub fn platform(&self) -> IntelPlatform {
        self.platform
    }
    /// Arrow Lake-S on LGA1851.
    pub fn is_arrow_lake(&self) -> bool {
        self.platform == IntelPlatform::Lga1851
    }
    pub fn mailbox(&self) -> &OcMailbox {
        &self.mailbox
    }
    pub fn base_ratio(&self) -> i32 {
        self.base_ratio
    }
    pub fn min_ratio(&self) -> i32 {
        self.min_ratio
    }
    pub fn ratio_limits_programmable(&self) -> bool {
        self.ratio_limits_programmable
    }
    pub fn tdp_programmable(&self) -> bool {
        self.tdp_programmable
    }
    pub fn tj_max(&self) -> i32 {
        self.tj_max
    }
    pub fn microcode_revision(&self) -> u32 {
        self.microcode_revision
    }
    /// The driver this CPU object talks through.
    pub fn driver(&self) -> &Arc<dyn KernelDriver> {
        &self.drv
    }

    fn read_brand_string() -> String {
        let mut bytes = Vec::with_capacity(48);
        for i in 0..3u32 {
            let (a, b, c, d) = cpuid(0x8000_0002 + i, 0);
            for reg in [a, b, c, d] {
                bytes.extend_from_slice(&reg.to_le_bytes());
            }
        }
        // Encoding.ASCII: bytes above 0x7F decode to '?'.
        let s: String = bytes.iter().map(|&b| if b < 0x80 { b as char } else { '?' }).collect();
        s.replace('\0', "").trim().to_string()
    }

    fn enumerate_topology() -> Result<Vec<LogicalCpu>> {
        let n = native::logical_cpu_count().min(64);
        let mut list = Vec::with_capacity(n);
        for i in 0..n as i32 {
            let (apic, core_id, pcore) = native::run_on_cpu(i, || {
                let (max_leaf, _, _, _) = cpuid(0, 0);
                let mut pcore = true;
                if max_leaf >= 0x1A {
                    let (l1a_eax, _, _, _) = cpuid(0x1A, 0);
                    let core_type = (l1a_eax >> 24) & 0xFF;
                    pcore = core_type != 0x20; // 0x20 = Atom (E-core), 0x40 = Core (P-core)
                }
                let (lb_eax, _, _, lb_edx) = cpuid(0xB, 0);
                let apic = lb_edx;
                let smt_shift = lb_eax & 0x1F;
                (apic, (apic >> smt_shift) as i32, pcore)
            })?;
            list.push(LogicalCpu::new(i, apic, core_id, pcore));
        }
        Ok(list)
    }

    // ------------------------------------------------------------- helpers
    fn read_or_throw(&self, msr: u32, cpu: i32) -> Result<u64> {
        match self.drv.read_msr(msr, cpu) {
            Some(v) => Ok(v),
            None => bail!("RDMSR 0x{msr:X} failed on CPU {cpu}."),
        }
    }

    fn write_or_throw(&self, msr: u32, v: u64, cpu: i32) -> Result<()> {
        if !self.drv.write_msr(msr, v, cpu) {
            bail!(
                "WRMSR 0x{msr:X} failed on CPU {cpu}: {}. The driver or firmware rejected this register write.",
                self.drv.last_error().unwrap_or_default()
            );
        }
        Ok(())
    }

    fn write_verified(&self, msr: u32, value: u64, cpu: i32) -> Result<()> {
        let before = self.read_or_throw(msr, cpu)?;
        self.write_or_throw(msr, value, cpu)?;
        let check = (|| -> Result<()> {
            let actual = self.read_or_throw(msr, cpu)?;
            if actual != value {
                bail!("MSR 0x{msr:X} ignored the request: requested 0x{value:016X}, read back 0x{actual:016X}.");
            }
            Ok(())
        })();
        if let Err(ex) = check {
            let restored =
                self.drv.write_msr(msr, before, cpu) && self.drv.read_msr(msr, cpu).is_some_and(|r| r == before);
            bail!(
                "{ex}{}",
                if restored { " Previous register value restored." } else { " Restore could not be verified." }
            );
        }
        Ok(())
    }

    fn encode_ratios(ratios: &[i32]) -> Result<u64> {
        if ratios.len() != 8 || ratios.iter().any(|&r| !(8..=120).contains(&r)) {
            bail!("Every turbo group needs an integer ratio between 8 and 120.");
        }
        let mut value = 0u64;
        for (i, &r) in ratios.iter().enumerate() {
            value |= (r as u64) << (8 * i);
        }
        Ok(value)
    }

    /// MSR_FLEX_RATIO bit 20: BIOS locked overclocking (typical on non-Z chipsets).
    pub fn is_oc_locked(&self) -> bool {
        self.drv.read_msr(Self::MSR_FLEX_RATIO, self.first_p_thread).is_some_and(|v| ((v >> 20) & 1) == 1)
    }

    // ------------------------------------------------------------- ratios
    /// Turbo ratio table for P-cores: `ratios[i]` applies when up to `cores[i]` cores are active.
    /// Returns `(ratios, cores)`.
    pub fn read_p_core_turbo_table(&self) -> Result<(Vec<i32>, Vec<i32>)> {
        let r = self.read_or_throw(Self::MSR_TURBO_RATIO_LIMIT, self.first_p_thread)?;
        let mut ratios = vec![0i32; 8];
        let mut cores = vec![0i32; 8];
        let c = self.drv.read_msr(Self::MSR_TURBO_RATIO_LIMIT_CORES, self.first_p_thread);
        for i in 0..8 {
            ratios[i] = ((r >> (8 * i)) & 0xFF) as i32;
            cores[i] = match c {
                Some(c) => ((c >> (8 * i)) & 0xFF) as i32,
                None => i as i32 + 1,
            };
        }
        Ok((ratios, cores))
    }

    /// Returns `(ratios, cores)`; both empty when there are no E-cores.
    pub fn read_e_core_turbo_table(&self) -> Result<(Vec<i32>, Vec<i32>)> {
        if self.e_core_count == 0 {
            return Ok((Vec::new(), Vec::new()));
        }
        let r = self.read_or_throw(Self::MSR_ATOM_TURBO_RATIO_LIMIT, self.first_e_thread)?;
        let mut ratios = vec![0i32; 8];
        let mut cores = vec![0i32; 8];
        let c = self.drv.read_msr(Self::MSR_ATOM_TURBO_RATIO_LIMIT_CORES, self.first_e_thread);
        for i in 0..8 {
            ratios[i] = ((r >> (8 * i)) & 0xFF) as i32;
            let count = match c {
                Some(c) => ((c >> (8 * i)) & 0xFF) as i32,
                None => 0,
            };
            cores[i] = if count > 0 && count <= self.e_core_count { count } else { 0 }; // 0xFF is not 255 active cores.
        }
        Ok((ratios, cores))
    }

    /// False for "F" parts (i5-14600KF, i7-13700F...), which have no integrated GPU: Intel marks
    /// them with an F in the model-number suffix of the brand string.
    pub fn has_integrated_graphics(&self) -> bool {
        !self.is_hedt() && !Self::brand_says_no_igpu(&self.brand_string)
    }

    fn brand_says_no_igpu(brand: &str) -> bool {
        // The model number is the token with a digit after "-", e.g. "i5-14600KF", or on Core
        // Ultra a bare number of three or more digits, e.g. "Ultra 7 265KF"; its suffix is the
        // letters after the last digit.
        let is_model_number = |t: &&str| {
            (t.contains('-') && t.chars().any(|c| c.is_ascii_digit()))
                || t.chars().take_while(|c| c.is_ascii_digit()).count() >= 3
        };
        brand.split_whitespace().filter(is_model_number).any(|t| {
            let suffix: String = t.chars().rev().take_while(|c| c.is_ascii_alphabetic()).collect();
            suffix.chars().any(|c| c.eq_ignore_ascii_case(&'F'))
        })
    }

    /// The first logical CPU of each physical P-core, in core order (one per core: Hyper-Threading
    /// siblings share the core's ratio ceiling).
    pub fn p_core_threads(&self) -> Vec<i32> {
        let mut seen = HashSet::new();
        self.logical_cpus.iter().filter(|c| c.is_p_core && seen.insert(c.core_id)).map(|c| c.index).collect()
    }

    /// E-core clusters: the E-core logical CPUs that share an L2 cache (CPUID leaf 4), in order.
    /// Intel E-cores run one clock per cluster of four, and the ratio ceiling set on any of them
    /// applies to the whole cluster (on the i5-14600KF, 0x1D on E-core 6 moved E-cores 6-9 only).
    pub fn e_core_clusters(&self) -> Vec<Vec<i32>> {
        self.e_clusters
            .get_or_init(|| {
                let mut clusters: Vec<(u32, Vec<i32>)> = Vec::new();
                for c in self.logical_cpus.iter().filter(|c| !c.is_p_core) {
                    let key = native::run_on_cpu(c.index, l2_cluster_key).unwrap_or(c.apic_id >> 3);
                    match clusters.iter_mut().find(|(k, _)| *k == key) {
                        Some((_, v)) => v.push(c.index),
                        None => clusters.push((key, vec![c.index])),
                    }
                }
                clusters.into_iter().map(|(_, v)| v).collect()
            })
            .clone()
    }

    /// Each E-core cluster's ratio ceiling (mailbox 0x1C on its first E-core).
    pub fn read_e_cluster_ratio_ceilings(&self) -> Vec<Option<i32>> {
        self.e_core_clusters()
            .iter()
            .map(|cl| OcMailbox::new(self.drv.clone(), cl[0]).read_core_ratio_ceiling())
            .collect()
    }

    /// One ratio per E-core cluster, in `e_core_clusters` order. The E-core turbo table is raised
    /// to the highest value first if it is below it, as for the P-cores.
    pub fn write_e_cluster_ratio_ceilings(&self, ratios: &[i32]) -> Result<()> {
        let clusters = self.e_core_clusters();
        if ratios.len() != clusters.len() {
            bail!("Expected one ratio per E-core cluster ({}), got {}.", clusters.len(), ratios.len());
        }
        if ratios.iter().any(|r| !(8..=120).contains(r)) {
            bail!("Every E-core cluster needs a ratio between 8 and 120.");
        }
        let top = ratios.iter().copied().max().unwrap_or(0);
        let (table, _) = self.read_e_core_turbo_table()?;
        let ceilings_before: Vec<(i32, Option<i32>)> = clusters
            .iter()
            .map(|cl| (cl[0], OcMailbox::new(self.drv.clone(), cl[0]).read_core_ratio_ceiling()))
            .collect();
        let table_changed = table.iter().any(|&r| r > 0 && r != top);
        if table_changed {
            let raised: Vec<i32> = table.iter().map(|&r| if r == 0 { 0 } else { top }).collect();
            self.write_e_core_turbo_table(&raised)?;
        }
        let mut applied = 0usize;
        for (cl, r) in clusters.iter().zip(ratios) {
            if let Err(e) = OcMailbox::new(self.drv.clone(), cl[0]).set_core_ratio_ceiling(*r) {
                for &(cpu, prev) in &ceilings_before[..applied] {
                    if let Some(prev) = prev {
                        let _ = OcMailbox::new(self.drv.clone(), cpu).set_core_ratio_ceiling(prev);
                    }
                }
                if table_changed {
                    let _ = self.write_e_core_turbo_table(&table);
                }
                return Err(e);
            }
            applied += 1;
        }
        Ok(())
    }

    /// Each P-core's own ratio ceiling (mailbox 0x1C on that core), in `p_core_threads` order.
    pub fn read_p_core_ratio_ceilings(&self) -> Vec<Option<i32>> {
        self.p_core_threads().into_iter().map(|t| OcMailbox::new(self.drv.clone(), t).read_core_ratio_ceiling()).collect()
    }

    /// Per physical core ratios, the way MSI Dragon Power's "Per Core Ratio" works: each P-core's
    /// own ratio ceiling (mailbox 0x1D run on that core). One value per P-core, in
    /// `p_core_threads` order. The turbo table still bounds the result, so its entries are raised
    /// to the highest per-core value first if they are below it.
    pub fn write_p_core_ratio_ceilings(&self, ratios: &[i32]) -> Result<()> {
        let threads = self.p_core_threads();
        if ratios.len() != threads.len() {
            bail!("Expected one ratio per P-core ({}), got {}.", threads.len(), ratios.len());
        }
        if ratios.iter().any(|r| !(8..=120).contains(r)) {
            bail!("Every P-core needs a ratio between 8 and 120.");
        }
        if self.is_hedt() {
            return self.write_hedt_ratio_ceilings(&threads, ratios);
        }
        let top = ratios.iter().copied().max().unwrap_or(0);
        let table_before = self.read_p_core_turbo_table().ok().map(|(t, _)| t);
        let ceilings_before: Vec<(i32, Option<i32>)> = threads
            .iter()
            .map(|&t| (t, OcMailbox::new(self.drv.clone(), t).read_core_ratio_ceiling()))
            .collect();
        // The table, domain 0 and every core's ceiling go to the highest per-core value first
        // (always: skipping it when the table already matched left a lower domain-0 ratio, set by
        // another tool, capping every core), then each core is set to its own value.
        self.write_p_core_turbo_table(&[top; 8])?;
        for (t, r) in threads.iter().zip(ratios) {
            if let Err(e) = OcMailbox::new(self.drv.clone(), *t).set_core_ratio_ceiling(*r) {
                if let Some(prev_table) = &table_before {
                    let _ = self.write_p_core_turbo_table(prev_table);
                }
                for &(cpu, prev) in &ceilings_before {
                    if let Some(prev) = prev {
                        let _ = OcMailbox::new(self.drv.clone(), cpu).set_core_ratio_ceiling(prev);
                    }
                }
                return Err(e);
            }
        }
        Ok(())
    }

    /// The per-core limits on LGA2066, leaving the turbo table alone where it already allows them.
    ///
    /// These CPUs ship with a different limit on each core (x45 to x47 on the i9-10900X) above a
    /// table that lowers the ratio as more cores work (x47 for two, x43 for all ten). Raising the
    /// whole table to the highest limit first, as LGA1700 does, would turn lowering one core into
    /// an all-core overclock of the other nine. Only a limit above the whole table raises it, and
    /// then only the groups that many cores can be active in.
    fn write_hedt_ratio_ceilings(&self, threads: &[i32], ratios: &[i32]) -> Result<()> {
        let before = self.read_turbo_state()?;
        let (table, cores) = self.read_p_core_turbo_table()?;
        let attempt = (|| -> Result<()> {
            let raised = raise_turbo_groups(&table, &cores, ratios);
            if raised != table {
                self.write_verified(Self::MSR_TURBO_RATIO_LIMIT, Self::encode_ratios(&raised)?, self.first_p_thread)?;
            }
            for (&t, &r) in threads.iter().zip(ratios) {
                OcMailbox::new(self.drv.clone(), t).set_core_ratio_ceiling(r)?;
            }
            Ok(())
        })();
        attempt.map_err(|e| match self.restore_turbo_state(&before) {
            Ok(()) => anyhow!("{e} Previous ratios restored."),
            Err(why) => anyhow!("{e} Restoring the previous ratios failed: {why}"),
        })
    }

    /// The whole turbo set-up: the table by active cores, and each core's own limit.
    pub fn read_turbo_state(&self) -> Result<TurboState> {
        Ok(TurboState {
            table: self.read_or_throw(Self::MSR_TURBO_RATIO_LIMIT, self.first_p_thread)?,
            domain_ratio: self.core_domain_ratio(),
            ceilings: self
                .p_core_threads()
                .into_iter()
                .map(|t| (t, OcMailbox::new(self.drv.clone(), t).read_core_ratio_ceiling()))
                .collect(),
        })
    }

    fn core_domain_ratio(&self) -> Option<i32> {
        self.mailbox.read_domain(OcMailbox::DOMAIN_CORE).ok().map(|d| d.max_ratio).filter(|&ratio| ratio > 0)
    }

    /// Puts all of it back. A part that fails does not stop the rest from being tried.
    pub fn restore_turbo_state(&self, state: &TurboState) -> Result<()> {
        let table = || -> Result<()> {
            if self.read_or_throw(Self::MSR_TURBO_RATIO_LIMIT, self.first_p_thread)? != state.table {
                self.write_verified(Self::MSR_TURBO_RATIO_LIMIT, state.table, self.first_p_thread)?;
            }
            Ok(())
        };
        let domain = || -> Result<()> {
            if let Some(ratio) = state.domain_ratio.filter(|&ratio| self.core_domain_ratio() != Some(ratio)) {
                let mut settings = self.mailbox.read_domain(OcMailbox::DOMAIN_CORE)?;
                settings.max_ratio = ratio;
                self.mailbox.write_domain(OcMailbox::DOMAIN_CORE, &settings)?;
            }
            Ok(())
        };
        let mut failed: Vec<String> = [table(), domain()].into_iter().filter_map(|r| r.err()).map(|e| e.to_string()).collect();
        for &(t, ceiling) in &state.ceilings {
            if let Some(ceiling) = ceiling
                && let Err(e) = OcMailbox::new(self.drv.clone(), t).set_core_ratio_ceiling(ceiling)
            {
                failed.push(e.to_string());
            }
        }
        if !failed.is_empty() {
            bail!("{}", failed.join(" "));
        }
        Ok(())
    }

    pub fn write_p_core_turbo_table(&self, ratios: &[i32]) -> Result<()> {
        let v = Self::encode_ratios(ratios)?;
        let before = self.read_or_throw(Self::MSR_TURBO_RATIO_LIMIT, self.first_p_thread)?;
        // Captured before anything is written, so a failure part-way through can put all three
        // places back, not just the table.
        let domain_before = self.mailbox.read_domain(OcMailbox::DOMAIN_CORE).ok();
        let ceilings_before: Vec<(i32, Option<i32>)> = self
            .p_core_threads()
            .into_iter()
            .map(|t| (t, OcMailbox::new(self.drv.clone(), t).read_core_ratio_ceiling()))
            .collect();
        self.write_verified(Self::MSR_TURBO_RATIO_LIMIT, v, self.first_p_thread)?;
        // The OC mailbox carries its own ceiling for the core domain; raise it when the table goes above it.
        let wanted = ratios.iter().copied().max().unwrap_or(0);
        let ceiling = (|| -> Result<()> {
            let mut d = self.mailbox.read_domain(OcMailbox::DOMAIN_CORE)?;
            // MSI Dragon Power sets the domain-0 ratio and the core ratio ceiling (mailbox
            // 0x1C/0x1D) to exactly the requested maximum, down as well as up; a register snapshot
            // of its "CPU Ratio 50" showed 0x1AD, domain 0 and 0x1C all at x50. Do the same so
            // the three never disagree.
            if d.max_ratio > 0 && d.max_ratio != wanted {
                d.max_ratio = wanted;
                self.mailbox.write_domain(OcMailbox::DOMAIN_CORE, &d)?;
            }
            // The ceiling is per core (it answers for the core the command runs on: P-core 0 read
            // x54 while P-cores 1-5 read x55), so set it on every P-core, not just the first.
            for t in self.p_core_threads() {
                OcMailbox::new(self.drv.clone(), t).set_core_ratio_ceiling(wanted)?;
            }
            Ok(())
        })();
        if let Err(ex) = ceiling {
            let mut restored = self.drv.write_msr(Self::MSR_TURBO_RATIO_LIMIT, before, self.first_p_thread)
                && self.drv.read_msr(Self::MSR_TURBO_RATIO_LIMIT, self.first_p_thread).is_some_and(|a| a == before);
            if let Some(d) = &domain_before {
                restored &= self.mailbox.write_domain(OcMailbox::DOMAIN_CORE, d).is_ok();
            }
            for (t, c) in &ceilings_before {
                if let Some(c) = c.filter(|&c| c > 0) {
                    restored &= OcMailbox::new(self.drv.clone(), *t).set_core_ratio_ceiling(c).is_ok();
                }
            }
            bail!(
                "OC mailbox ceiling could not be verified: {ex}{}",
                if restored {
                    " Previous turbo table, core ratio and per-core limits restored."
                } else {
                    " Restoring the previous ratios could not be verified everywhere."
                }
            );
        }
        Ok(())
    }

    pub fn write_e_core_turbo_table(&self, ratios: &[i32]) -> Result<()> {
        if self.e_core_count == 0 {
            return Ok(());
        }
        let (current, _) = self.read_e_core_turbo_table()?;
        if ratios.len() != 8 || !current.iter().any(|&r| r > 0) {
            bail!("No usable eight-entry E-core table.");
        }
        let mut v = 0u64;
        for i in 0..8 {
            // Firmware can expose one populated group and seven zero entries.
            // Keep inactive entries zero instead of inventing additional turbo groups.
            let invalid = if current[i] == 0 { ratios[i] != 0 } else { ratios[i] < 8 || ratios[i] > 120 };
            if invalid {
                bail!("Active E-core groups require ratios 8–120; inactive groups must remain zero.");
            }
            v |= (ratios[i] as u64) << (8 * i);
        }
        // MSR 0x650 is per E-core cluster, not per package: written on the first E-core only, the
        // i5-14600KF's second four-core cluster stayed at x40 while the first went to x41. Write
        // it, and the E-core ratio ceiling below, on every E-core thread; first one first, so a
        // rejected value fails before anything else has changed.
        let mut e_threads: Vec<i32> = self.logical_cpus.iter().filter(|c| !c.is_p_core).map(|c| c.index).collect();
        e_threads.sort_by_key(|&t| t != self.first_e_thread);
        let wanted = ratios.iter().copied().max().unwrap_or(0);
        let ceilings_before: Vec<(i32, Option<i32>)> = e_threads
            .iter()
            .map(|&t| (t, OcMailbox::new(self.drv.clone(), t).read_core_ratio_ceiling()))
            .collect();
        let mut written: Vec<(i32, u64)> = Vec::new();
        let r: Result<()> = (|| {
            for &t in &e_threads {
                let before = self.read_or_throw(Self::MSR_ATOM_TURBO_RATIO_LIMIT, t)?;
                written.push((t, before));
                self.write_verified(Self::MSR_ATOM_TURBO_RATIO_LIMIT, v, t)?;
            }
            // The core ratio ceiling (mailbox 0x1C/0x1D) is per core type: read on an E-core it
            // returns the E-core ceiling (0x2828, x40 on the i5-14600KF). Set it from each E-core
            // so ratios above the fused x40 are not capped there, as for the P-cores.
            for &t in &e_threads {
                OcMailbox::new(self.drv.clone(), t)
                    .set_core_ratio_ceiling(wanted)
                    .map_err(|ex| anyhow::anyhow!("E-core ratio ceiling could not be verified: {ex}"))?;
            }
            Ok(())
        })();
        if let Err(ex) = r {
            let mut restored = true;
            for &(t, before) in &written {
                restored &= self.drv.write_msr(Self::MSR_ATOM_TURBO_RATIO_LIMIT, before, t)
                    && self.drv.read_msr(Self::MSR_ATOM_TURBO_RATIO_LIMIT, t).is_some_and(|a| a == before);
            }
            for (t, c) in &ceilings_before {
                if let Some(c) = c.filter(|&c| c > 0) {
                    restored &= OcMailbox::new(self.drv.clone(), *t).set_core_ratio_ceiling(c).is_ok();
                }
            }
            bail!(
                "{ex}{}",
                if restored { " Previous E-core table restored." } else { " E-core table restore could not be verified." }
            );
        }
        Ok(())
    }

    /// The all-core P ratio: the lowest entry of the turbo table (largest active-core group).
    pub fn read_p_core_all_core_ratio(&self) -> Result<i32> {
        let (ratios, _) = self.read_p_core_turbo_table()?;
        Ok(ratios.into_iter().filter(|&r| r > 0).min().unwrap_or(self.base_ratio))
    }

    pub fn read_e_core_all_core_ratio(&self) -> Result<i32> {
        if self.e_core_count == 0 {
            // E-cores disabled in the BIOS: MSR 0x650 still holds the E-core table and reads
            // from a P-core (x40 on the Z790 MPOWER), which is what MSI Dragon Power shows.
            let r = self.read_or_throw(Self::MSR_ATOM_TURBO_RATIO_LIMIT, self.first_p_thread)?;
            return Ok((0..8).map(|i| ((r >> (8 * i)) & 0xFF) as i32).filter(|&x| x > 0).min().unwrap_or(0));
        }
        let (ratios, _) = self.read_e_core_turbo_table()?;
        Ok(ratios.into_iter().filter(|&r| r > 0).min().unwrap_or(0))
    }

    pub fn write_p_core_all_core_ratio(&self, ratio: i32) -> Result<()> {
        self.write_p_core_turbo_table(&[ratio; 8])
    }

    pub fn write_e_core_all_core_ratio(&self, ratio: i32) -> Result<()> {
        if !(8..=120).contains(&ratio) {
            bail!("Specified argument was out of the range of valid values. (Parameter 'ratio')");
        }
        if self.e_core_count == 0 {
            // Same table through a P-core, populated groups only. Kept for when the E-cores are
            // enabled again; with them disabled it changes no running clock.
            let current = self.read_or_throw(Self::MSR_ATOM_TURBO_RATIO_LIMIT, self.first_p_thread)?;
            if current == 0 {
                bail!("No usable eight-entry E-core table.");
            }
            let mut v = 0u64;
            for i in 0..8 {
                if (current >> (8 * i)) & 0xFF != 0 {
                    v |= (ratio as u64) << (8 * i);
                }
            }
            return self.write_verified(Self::MSR_ATOM_TURBO_RATIO_LIMIT, v, self.first_p_thread);
        }
        let (current, _) = self.read_e_core_turbo_table()?;
        let table: Vec<i32> = current.iter().map(|&r| if r == 0 { 0 } else { ratio }).collect();
        self.write_e_core_turbo_table(&table)
    }

    // ------------------------------------------------------------- ring
    /// Programmed ring limit `(max, min)`. Some boards (including the tested MSI Z790) expose an
    /// additional mailbox ceiling. Only include it when the mailbox reports a nonzero ratio.
    /// This is a configured limit, not a measurement of the running ring clock.
    pub fn read_ring_ratio(&self) -> Result<(i32, i32)> {
        let v = self.read_or_throw(Self::MSR_UNCORE_RATIO_LIMIT, self.first_p_thread)?;
        let mut max = (v & 0x7F) as i32;
        let min = ((v >> 8) & 0x7F) as i32;
        if let Ok(d) = self.mailbox.read_domain(OcMailbox::DOMAIN_RING) {
            let mb = d.max_ratio;
            if mb > 0 {
                max = max.min(mb);
            }
        }
        Ok((max, min))
    }

    pub fn write_ring_ratio(&self, max: i32, min: Option<i32>) -> Result<()> {
        if !(4..=120).contains(&max) || min.is_some_and(|m| !(0..=120).contains(&m)) || min.is_some_and(|m| m > max) {
            bail!("Invalid ring ratio range.");
        }
        let mut v = self.read_or_throw(Self::MSR_UNCORE_RATIO_LIMIT, self.first_p_thread)?;
        let before = v;
        let cur_min = ((v >> 8) & 0x7F) as i32;
        v = (v & !0x7Fu64) | (max & 0x7F) as u64;
        let new_min = min.unwrap_or(cur_min.min(max)); // never leave min above max
        v = (v & !(0x7Fu64 << 8)) | (((new_min & 0x7F) as u64) << 8);
        self.write_verified(Self::MSR_UNCORE_RATIO_LIMIT, v, self.first_p_thread)?;
        let mailbox = (|| -> Result<()> {
            let mut d = self.mailbox.read_domain(OcMailbox::DOMAIN_RING)?;
            // ASUS can report a completely empty domain here;
            // do not turn a verified MSR write into an unrelated failed VF write.
            // Preserve the mailbox path on boards that expose it (tested on MSI).
            if OcMailbox::encode(&d) != 0 {
                d.max_ratio = max;
                self.mailbox.write_domain(OcMailbox::DOMAIN_RING, &d)?;
            }
            Ok(())
        })();
        if let Err(ex) = mailbox {
            let restored = self.drv.write_msr(Self::MSR_UNCORE_RATIO_LIMIT, before, self.first_p_thread)
                && self.drv.read_msr(Self::MSR_UNCORE_RATIO_LIMIT, self.first_p_thread).is_some_and(|a| a == before);
            bail!(
                "Ring ratio mailbox failed ({ex}). {}",
                if restored { "Previous ring register restored." } else { "Ring-register restore could not be verified." }
            );
        }
        Ok(())
    }

    pub fn read_current_ring_ratio(&self) -> i32 {
        match self.drv.read_msr(Self::MSR_UNCORE_PERF_STATUS, self.first_p_thread) {
            Some(v) => (v & 0x7F) as i32,
            None => 0,
        }
    }

    // ------------------------------------------------------------- live status
    /// Current ratio (bits 15:8) and VID in volts (bits 47:32, 1/8192 V) on a logical CPU.
    /// Returns `(ratio, vid)`.
    pub fn read_perf_status(&self, cpu: i32) -> Result<(i32, f64)> {
        let v = self.read_or_throw(Self::MSR_IA32_PERF_STATUS, cpu)?;
        Ok((((v >> 8) & 0xFF) as i32, ((v >> 32) & 0xFFFF) as f64 / 8192.0))
    }

    /// Highest current ratio across physical P-cores (one logical thread per core; HT siblings
    /// share the same core clock).
    pub fn read_max_current_p_ratio(&self) -> i32 {
        let mut max = 0;
        for cpu in self.p_core_threads() {
            if let Some(v) = self.drv.read_msr(Self::MSR_IA32_PERF_STATUS, cpu) {
                max = max.max(((v >> 8) & 0xFF) as i32);
            }
        }
        max
    }

    pub fn read_max_current_e_ratio(&self) -> Option<i32> {
        let mut max: Option<i32> = None;
        for c in self.logical_cpus.iter().filter(|c| !c.is_p_core) {
            if let Some(v) = self.drv.read_msr(Self::MSR_IA32_PERF_STATUS, c.index) {
                max = Some(max.unwrap_or(0).max(((v >> 8) & 0xFF) as i32));
            }
        }
        max
    }

    pub fn read_package_temperature(&self) -> Result<i32> {
        let v = self.read_or_throw(Self::MSR_IA32_PACKAGE_THERM_STATUS, self.first_p_thread)?;
        let delta = ((v >> 16) & 0x7F) as i32;
        Ok(self.tj_max - delta)
    }

    pub fn read_core_temperature(&self, cpu: i32) -> Result<i32> {
        let v = self.read_or_throw(Self::MSR_IA32_THERM_STATUS, cpu)?;
        Ok(self.tj_max - ((v >> 16) & 0x7F) as i32)
    }

    // ------------------------------------------------------------- power limits
    fn rapl_power_unit_raw(&self) -> Result<u64> {
        if let Some(&u) = self.rapl_power_unit.get() {
            return Ok(u);
        }
        let u = self.read_or_throw(Self::MSR_RAPL_POWER_UNIT, self.first_p_thread)?;
        let _ = self.rapl_power_unit.set(u);
        Ok(u)
    }

    pub fn power_unit(&self) -> Result<f64> {
        let u = self.rapl_power_unit_raw()?;
        Ok(1.0 / (1i32 << (u & 0xF)) as f64)
    }

    /// Seconds per count of MSR 0x610's time windows (MSR 0x606 bits 19:16; 1/1024 s on every CPU
    /// this tool supports).
    fn time_unit(&self) -> Result<f64> {
        let u = self.rapl_power_unit_raw()?;
        Ok(1.0 / (1u32 << ((u >> 16) & 0xF)) as f64)
    }

    /// Sets PL1's time window to the nearest one the register can hold, leaving both limits alone.
    pub fn write_pl1_seconds(&self, seconds: f64) -> Result<()> {
        let field = time_window_raw(seconds, self.time_unit()?);
        let v = self.read_or_throw(Self::MSR_PKG_POWER_LIMIT, self.first_p_thread)?;
        if ((v >> 63) & 1) == 1 {
            bail!("Package power limits are locked by the BIOS (MSR 0x610 bit 63).");
        }
        self.write_verified(Self::MSR_PKG_POWER_LIMIT, (v & !(0x7F << 17)) | (field << 17), self.first_p_thread)
    }

    pub fn read_package_power_limits(&self) -> Result<PackagePowerLimits> {
        let unit = self.power_unit()?;
        let v = self.read_or_throw(Self::MSR_PKG_POWER_LIMIT, self.first_p_thread)?;
        let pl1 = (v & 0x7FFF) as f64 * unit;
        let pl2 = ((v >> 32) & 0x7FFF) as f64 * unit;
        Ok(PackagePowerLimits {
            pl1,
            pl2,
            locked: ((v >> 63) & 1) == 1,
            pl1_enabled: ((v >> 15) & 1) == 1,
            pl2_enabled: ((v >> 47) & 1) == 1,
            pl1_seconds: time_window_seconds((v >> 17) & 0x7F, self.time_unit()?),
        })
    }

    pub fn write_package_power_limits(&self, pl1: Option<f64>, pl2: Option<f64>) -> Result<()> {
        let unit = self.power_unit()?;
        let mut v = self.read_or_throw(Self::MSR_PKG_POWER_LIMIT, self.first_p_thread)?;
        if ((v >> 63) & 1) == 1 {
            bail!("Package power limits are locked by the BIOS (MSR 0x610 bit 63).");
        }
        if let Some(p1) = pl1 {
            // Clamp, never mask: 4096 W at 1/8 W is 0x8000, which a mask turns into 0 W.
            let raw = power_limit_raw(p1, unit);
            v = (v & !0x7FFFu64) | raw | (1u64 << 15);
        }
        if let Some(p2) = pl2 {
            let raw = power_limit_raw(p2, unit);
            v = (v & !(0x7FFFu64 << 32)) | (raw << 32) | (1u64 << 47);
        }
        self.write_verified(Self::MSR_PKG_POWER_LIMIT, v, self.first_p_thread)
    }

    /// Package energy in joules, and the energy the 32-bit counter wraps at: 2^32 of this CPU's
    /// own unit (262144 J at Raptor Lake's 1/16384 J), not AMD's 65536 J.
    pub fn read_package_energy(&self) -> Result<(f64, f64)> {
        let u = self.rapl_power_unit_raw()?;
        let energy_unit = 1.0 / (1u64 << ((u >> 8) & 0x1F)) as f64;
        let e = self.read_or_throw(Self::MSR_PKG_ENERGY_STATUS, self.first_p_thread)?;
        Ok((
            (e & 0xFFFF_FFFF) as f64 * energy_unit,
            4294967296.0 * energy_unit,
        ))
    }
}

/// Test doubles shared by the Intel CPU and OC mailbox tests (the C# test project's `FakeDriver`).
#[cfg(test)]
pub(crate) mod fakes {
    use std::any::Any;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, MutexGuard};

    use anyhow::{Result, bail};

    use crate::hw::KernelDriver;
    use crate::hw::native::lock;

    pub struct FakeState {
        pub ignore_voltage: bool,
        pub ignore_ratio: bool,
        pub ignore_bclk: bool,
        pub fail_mailbox_response: bool,
        pub registers: HashMap<u32, u64>,
        pub domains: HashMap<i32, u32>,
        pub bclk_khz: u32,
        /// `(reg, value, cpu)` for every WRMSR.
        pub writes: Vec<(u32, u64, i32)>,
        response: u64,
        response_reads: i32,
        mailbox_written: bool,
    }

    pub struct FakeDriver {
        state: Mutex<FakeState>,
    }

    impl FakeDriver {
        pub fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeState {
                    ignore_voltage: false,
                    ignore_ratio: false,
                    ignore_bclk: false,
                    fail_mailbox_response: false,
                    registers: HashMap::from([(0x650, 0x2B2B_2B2B_2B2B_2B2B)]),
                    domains: HashMap::new(),
                    bclk_khz: 100_000,
                    writes: Vec::new(),
                    response: 0,
                    response_reads: 0,
                    mailbox_written: false,
                }),
            })
        }

        pub fn state(&self) -> MutexGuard<'_, FakeState> {
            lock(&self.state)
        }
    }

    impl KernelDriver for FakeDriver {
        fn name(&self) -> String {
            "simulation".into()
        }
        fn is_open(&self) -> bool {
            true
        }
        fn read_msr(&self, index: u32, _cpu: i32) -> Option<u64> {
            let mut s = self.state();
            let value = if index == 0x150 { s.response } else { s.registers.get(&index).copied().unwrap_or(0) };
            if index == 0x150 && s.mailbox_written && s.fail_mailbox_response {
                s.response_reads += 1;
                if s.response_reads == 2 {
                    return None;
                }
            }
            Some(value)
        }
        fn write_msr(&self, index: u32, value: u64, cpu: i32) -> bool {
            let mut s = self.state();
            s.writes.push((index, value, cpu));
            if index == 0x150 {
                let command = ((value >> 32) & 255) as i32;
                let domain = ((value >> 40) & 255) as i32;
                if command == 0x11 && !s.ignore_voltage {
                    s.domains.insert(domain, value as u32);
                } else if command == 0x23 && !s.ignore_bclk {
                    s.bclk_khz = (value as u32) & 0x1F_FFFF;
                }
                s.response = match command {
                    0x10 => s.domains.get(&domain).copied().unwrap_or(0) as u64,
                    0x22 => s.bclk_khz as u64,
                    _ => 0,
                };
                s.mailbox_written = true;
                s.response_reads = 0;
            } else if !(s.ignore_ratio && index == 0x1AD) {
                s.registers.insert(index, value);
            }
            true
        }
        fn read_io_port_byte(&self, _port: u16) -> Result<u8> {
            bail!("not supported")
        }
        fn read_io_port_word(&self, _port: u16) -> Result<u16> {
            bail!("not supported")
        }
        fn read_io_port_dword(&self, _port: u16) -> Result<u32> {
            bail!("not supported")
        }
        fn write_io_port_byte(&self, _port: u16, _value: u8) -> Result<()> {
            bail!("not supported")
        }
        fn write_io_port_word(&self, _port: u16, _value: u16) -> Result<()> {
            bail!("not supported")
        }
        fn write_io_port_dword(&self, _port: u16, _value: u32) -> Result<()> {
            bail!("not supported")
        }
        fn read_pci_config(&self, _bus: u8, _device: u8, _function: u8, _offset: u16) -> Option<u32> {
            panic!("not supported")
        }
        fn write_pci_config(&self, _bus: u8, _device: u8, _function: u8, _offset: u16, _value: u32) -> bool {
            panic!("not supported")
        }
        fn as_any(&self) -> &dyn Any {
            self
        }
    }
}

/// MSR 0x610's 15-bit power field for `watts`, clamped to the field rather than masked into it.
fn power_limit_raw(watts: f64, unit: f64) -> u64 {
    ((watts / unit).round_ties_even().max(0.0) as u64).min(0x7FFF)
}

/// MSR 0x610's 7-bit time window: `2^Y * (1 + Z/4)` time units, Y in the low five bits.
fn time_window_seconds(field: u64, unit: f64) -> f64 {
    2f64.powi((field & 0x1F) as i32) * (1.0 + ((field >> 5) & 3) as f64 / 4.0) * unit
}

/// The field whose window is nearest `seconds`: the register only has four steps per doubling.
fn time_window_raw(seconds: f64, unit: f64) -> u64 {
    let off = |field: u64| (time_window_seconds(field, unit) - seconds).abs();
    (0..0x80).min_by(|&a, &b| off(a).total_cmp(&off(b))).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::fakes::FakeDriver;
    use super::*;
    use crate::hw::oc_mailbox::VfDomainSettings;

    #[test]
    fn the_time_window_field_takes_the_nearest_step_and_keeps_the_limits() {
        let unit = 1.0 / 1024.0;
        for seconds in [1.0, 28.0, 56.0, 96.0, 448.0] {
            assert_eq!(time_window_seconds(time_window_raw(seconds, unit), unit), seconds);
        }
        assert_eq!(time_window_seconds(time_window_raw(29.0, unit), unit), 28.0);
        for field in 0..0x80 {
            assert_eq!(time_window_raw(time_window_seconds(field, unit), unit), field);
        }

        let d = FakeDriver::new();
        // 550 W for both limits at 1/8 W, both on and clamping, PL1 over 1 s.
        let before = 0x0042_9130_0015_9130u64;
        d.state().registers.extend([(0x606, 0x000A_0E03), (0x610, before)]);
        let c = cpu(&d);
        assert_eq!(c.read_package_power_limits().unwrap().pl1_seconds, 1.0);
        c.write_pl1_seconds(56.0).unwrap();
        let after = c.read_package_power_limits().unwrap();
        assert_eq!((after.pl1, after.pl2, after.pl1_seconds), (550.0, 550.0, 56.0));
        assert_eq!(d.state().registers[&0x610] & !(0x7F << 17), before & !(0x7F << 17));

        d.state().registers.insert(0x610, before | 1 << 63);
        assert!(c.write_pl1_seconds(28.0).is_err(), "a locked register must not be written");
    }

    #[test]
    fn power_limit_field_clamps_instead_of_wrapping() {
        // 4096 W in 1/8 W units is 0x8000; masked it would have become 0 W.
        assert_eq!(power_limit_raw(4096.0, 0.125), 0x7FFF);
        assert_eq!(power_limit_raw(4095.875, 0.125), 0x7FFF);
        assert_eq!(power_limit_raw(253.0, 0.125), 2024);
        assert_eq!(power_limit_raw(-1.0, 0.125), 0);
    }

    fn cpu(d: &Arc<FakeDriver>) -> IntelCpu {
        IntelCpu::with_topology(d.clone(), vec![LogicalCpu::new(0, 0, 0, true), LogicalCpu::new(1, 2, 1, false)])
            .unwrap()
    }

    #[test]
    fn e_core_write_uses_e_thread_and_verifies_it() {
        let d = FakeDriver::new();
        let c = cpu(&d);
        c.write_e_core_all_core_ratio(43).unwrap();
        let last = d.state().writes.iter().rev().find(|w| w.0 == 0x650).copied().unwrap();
        assert!(last.2 == 1, "Used P thread for E-core write");
    }

    #[test]
    fn ignored_p_core_table_fails() {
        let d = FakeDriver::new();
        d.state().ignore_ratio = true;
        let c = cpu(&d);
        assert!(c.write_p_core_all_core_ratio(54).is_err());
    }

    #[test]
    fn asus_single_entry_e_core_table_preserves_unused_entries() {
        let d = FakeDriver::new();
        d.state().registers.insert(0x650, 44);
        cpu(&d).write_e_core_all_core_ratio(42).unwrap();
        assert!(d.state().registers[&0x650] == 42, "Filled unused E-core entries");
        cpu(&d).write_e_core_turbo_table(&[44, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        assert!(d.state().registers[&0x650] == 44, "Sparse table restore failed");
        assert!(cpu(&d).write_e_core_turbo_table(&[44; 8]).is_err());
    }

    #[test]
    fn populated_msi_style_e_core_groups_all_update() {
        let d = FakeDriver::new();
        cpu(&d).write_e_core_all_core_ratio(44).unwrap();
        assert!(d.state().registers[&0x650] == 0x2C2C_2C2C_2C2C_2C2C, "Dropped populated E-core groups");
    }

    #[test]
    fn rejected_mailbox_ceiling_restores_p_core_table() {
        let d = FakeDriver::new();
        {
            let mut s = d.state();
            s.ignore_voltage = true;
            s.domains.insert(0, 50);
            s.registers.insert(0x1AD, 0x3232_3232_3232_3232);
        }
        let c = cpu(&d);
        assert!(c.write_p_core_all_core_ratio(55).is_err());
        assert!(d.state().registers[&0x1AD] == 0x3232_3232_3232_3232, "Partial table write not restored");
    }

    #[test]
    fn f_parts_have_no_integrated_graphics() {
        assert!(IntelCpu::brand_says_no_igpu("Intel(R) Core(TM) i5-14600KF"));
        assert!(IntelCpu::brand_says_no_igpu("13th Gen Intel(R) Core(TM) i5-13400F"));
        assert!(!IntelCpu::brand_says_no_igpu("Intel(R) Core(TM) i9-14900K"));
        assert!(!IntelCpu::brand_says_no_igpu("Intel(R) Core(TM) i9-14900KS"));
        assert!(!IntelCpu::brand_says_no_igpu("12th Gen Intel(R) Core(TM) i7-12700"));
        assert!(IntelCpu::brand_says_no_igpu("Intel(R) Core(TM) Ultra 7 265KF"));
        assert!(IntelCpu::brand_says_no_igpu("Intel(R) Core(TM) Ultra 5 225F"));
        assert!(!IntelCpu::brand_says_no_igpu("Intel(R) Core(TM) Ultra 7 270K Plus"));
        assert!(!IntelCpu::brand_says_no_igpu("Intel(R) Core(TM) Ultra 9 285K"));
    }

    #[test]
    fn arrow_lake_is_lga1851_and_the_refresh_is_named() {
        assert_eq!(
            identify_model(0xC6, "Intel(R) Core(TM) Ultra 7 270K Plus"),
            ("Core Ultra 200S Plus (Arrow Lake-S Refresh)".to_string(), IntelPlatform::Lga1851)
        );
        assert_eq!(identify_model(0xC6, "Intel(R) Core(TM) Ultra 9 285K").1, IntelPlatform::Lga1851);
        assert_eq!(identify_model(0xB7, "Intel(R) Core(TM) i5-14600KF").1, IntelPlatform::Lga1700);
        assert_eq!(identify_model(0xC5, "Intel(R) Core(TM) Ultra 9 285H").1, IntelPlatform::Mobile);
        assert_eq!(identify_model(0x01, "").1, IntelPlatform::Unknown);
    }

    #[test]
    fn core_x_is_lga2066_and_its_xeon_siblings_are_not() {
        assert_eq!(
            identify_model(0x55, "Intel(R) Core(TM) i9-10900X CPU @ 3.70GHz"),
            ("Core X 10000 Series (Cascade Lake-X)".to_string(), IntelPlatform::Lga2066)
        );
        assert_eq!(identify_model(0x55, "Intel(R) Core(TM) i9-7900X CPU @ 3.30GHz").1, IntelPlatform::Lga2066);
        assert_eq!(identify_model(0x55, "Intel(R) Core(TM) i7-7800X CPU @ 3.50GHz").1, IntelPlatform::Lga2066);
        assert_eq!(identify_model(0x55, "Intel(R) Xeon(R) Gold 6140 CPU @ 2.30GHz").1, IntelPlatform::Unknown);
        assert_eq!(identify_model(0x55, "Intel(R) Xeon(R) W-2295 CPU @ 3.00GHz").1, IntelPlatform::Unknown);
    }

    /// The i9-10900X's own table and limits, read on the X299 PRO.
    #[test]
    fn lga2066_turbo_table_rises_only_where_a_limit_needs_it() {
        let table = [47, 46, 43, 43, 43, 43, 43, 43];
        let cores = [2, 4, 8, 10, 16, 20, 24, 28];
        let stock = [45, 46, 45, 45, 47, 45, 46, 45, 47, 45];
        assert_eq!(raise_turbo_groups(&table, &cores, &stock), table, "its own limits change nothing");
        let mut one_lower = stock;
        one_lower[0] = 41;
        assert_eq!(raise_turbo_groups(&table, &cores, &one_lower), table, "lowering a core is no overclock of the rest");
        let mut one_higher = stock;
        one_higher[4] = 48;
        assert_eq!(raise_turbo_groups(&table, &cores, &one_higher), [48, 46, 43, 43, 43, 43, 43, 43]);
        assert_eq!(raise_turbo_groups(&table, &cores, &[48; 10]), [48, 48, 48, 48, 43, 43, 43, 43]);
    }

    #[test]
    fn out_of_range_turbo_table_rejected_before_hardware_writes() {
        let d = FakeDriver::new();
        let c = cpu(&d);
        d.state().writes.clear();
        assert!(c.write_p_core_all_core_ratio(256).is_err());
        assert!(d.state().writes.is_empty(), "Invalid request wrote hardware");
    }

    #[test]
    fn rejected_ring_mailbox_restores_the_ring_register() {
        let d = FakeDriver::new();
        {
            let mut s = d.state();
            s.ignore_voltage = true;
            s.registers.insert(0x620, 0x0832);
            s.domains.insert(OcMailbox::DOMAIN_RING, 50);
        }
        assert!(cpu(&d).write_ring_ratio(49, None).is_err());
        assert!(d.state().registers[&0x620] == 0x0832, "Partial ring change not restored");
    }

    #[test]
    fn empty_ring_mailbox_does_not_reject_the_architectural_ratio_control() {
        let d = FakeDriver::new();
        {
            let mut s = d.state();
            s.ignore_voltage = true;
            s.registers.insert(0x620, 0x0832);
        }
        cpu(&d).write_ring_ratio(43, None).unwrap();
        let s = d.state();
        assert!(s.registers[&0x620] == 0x082B, "Ring register not retained");
        assert!(
            !s.writes.iter().any(|w| w.0 == 0x150 && ((w.1 >> 32) & 255) == 0x11),
            "Wrote an empty mailbox domain"
        );
    }

    #[test]
    fn msi_style_ring_mailbox_preserves_voltage_and_updates_both_ceilings() {
        let d = FakeDriver::new();
        d.state().registers.insert(0x620, 0x0832);
        let settings = VfDomainSettings { max_ratio: 50, target_volts: 1.3, override_mode: true, offset_volts: -0.05 };
        let original = OcMailbox::encode(&settings);
        d.state().domains.insert(OcMailbox::DOMAIN_RING, original);
        cpu(&d).write_ring_ratio(49, None).unwrap();
        let s = d.state();
        assert!(s.registers[&0x620] == 0x0831, "MSR ceiling not updated");
        assert!(
            s.domains[&OcMailbox::DOMAIN_RING] == ((original & !255u32) | 49),
            "Mailbox ceiling or voltage changed incorrectly"
        );
    }

    #[test]
    fn invalid_e_core_count_map_does_not_invent_255_active_cores() {
        let d = FakeDriver::new();
        d.state().registers.insert(0x651, u64::MAX);
        assert!(cpu(&d).read_e_core_turbo_table().unwrap().1.iter().all(|&c| c == 0), "Invalid active core count");
    }

    #[test]
    fn ring_mailbox_with_voltage_but_automatic_ratio_still_receives_its_ceiling() {
        let d = FakeDriver::new();
        d.state().registers.insert(0x620, 0x0832);
        let original = OcMailbox::encode(&VfDomainSettings { target_volts: 1.3, override_mode: true, ..Default::default() });
        d.state().domains.insert(OcMailbox::DOMAIN_RING, original);
        cpu(&d).write_ring_ratio(49, None).unwrap();
        assert!(d.state().domains[&OcMailbox::DOMAIN_RING] == (original | 49), "Populated mailbox was skipped");
    }

    #[test]
    fn detects_enabled_disabled_and_absent_e_cores() {
        let d = FakeDriver::new();
        // Hybrid desktop with active E-cores
        let mut active = IntelCpu::with_driver_only_for_test(d.clone());
        active.is_hybrid = true;
        active.model = 0xB7;
        active.p_core_count = 8;
        active.e_core_count = 16;
        assert!(active.e_cores_enabled());
        assert!(active.has_e_core_support());
        assert!(!active.e_cores_disabled());

        // Hybrid desktop with E-cores disabled in BIOS (CPUID hybrid flag set)
        let mut disabled_hybrid = IntelCpu::with_driver_only_for_test(d.clone());
        disabled_hybrid.is_hybrid = true;
        disabled_hybrid.model = 0xB7;
        disabled_hybrid.p_core_count = 8;
        disabled_hybrid.e_core_count = 0;
        assert!(!disabled_hybrid.e_cores_enabled());
        assert!(disabled_hybrid.has_e_core_support());
        assert!(disabled_hybrid.e_cores_disabled());

        // Hybrid desktop where BIOS cleared CPUID hybrid flag and zeroed MSR 0x650 (model 0xB7 / 0xC6)
        let d_zero = FakeDriver::new();
        d_zero.state().registers.insert(IntelCpu::MSR_ATOM_TURBO_RATIO_LIMIT, 0);
        let mut disabled_model = IntelCpu::with_driver_only_for_test(d_zero.clone());
        disabled_model.is_hybrid = false;
        disabled_model.model = 0xC6;
        disabled_model.p_core_count = 8;
        disabled_model.e_core_count = 0;
        assert!(!disabled_model.e_cores_enabled());
        assert!(disabled_model.has_e_core_support());
        assert!(disabled_model.e_cores_disabled());

        // Hybrid desktop where BIOS cleared hybrid flag on 0x97 but MSR 0x650 still reads a table
        let d_msr = FakeDriver::new();
        d_msr.state().registers.insert(IntelCpu::MSR_ATOM_TURBO_RATIO_LIMIT, 0x28);
        let mut disabled_msr = IntelCpu::with_driver_only_for_test(d_msr);
        disabled_msr.is_hybrid = false;
        disabled_msr.model = 0x97;
        disabled_msr.p_core_count = 8;
        disabled_msr.e_core_count = 0;
        assert!(!disabled_msr.e_cores_enabled());
        assert!(disabled_msr.has_e_core_support());
        assert!(disabled_msr.e_cores_disabled());

        // Non-hybrid CPU with no E-cores at all (e.g. i5-12400F, MSR 0x650 == 0)
        let mut non_hybrid = IntelCpu::with_driver_only_for_test(d_zero);
        non_hybrid.is_hybrid = false;
        non_hybrid.model = 0x97;
        non_hybrid.p_core_count = 6;
        non_hybrid.e_core_count = 0;
        assert!(!non_hybrid.e_cores_enabled());
        assert!(!non_hybrid.has_e_core_support());
        assert!(!non_hybrid.e_cores_disabled());
    }
}
