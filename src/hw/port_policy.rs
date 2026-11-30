//! Which I/O ports the Linux root side may touch, and how its Super I/O configuration writes are
//! held to what Roch CPU does with them. Plain data in, a verdict out, so the rules can be tested
//! on any platform; `linux::direct` gathers the inputs and applies the verdict.
// Only the Linux helper enforces these; elsewhere the module is here for its tests.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::ops::RangeInclusive;

use super::super_io::{SuperIo, SuperIoKind};

/// The Super I/O configuration index/data pairs. The ACPI EC's pair (0x62/0x66) used to be
/// reachable too; nothing in Roch CPU uses it, and its commands write the EC's RAM.
pub const CONFIG_PORTS: [u16; 4] = [0x2E, 0x2F, 0x4E, 0x4F];

/// The PCI configuration mechanism and the reset control register at 0xCF9.
pub const PCI_CONFIG_PORTS: RangeInclusive<u16> = 0xCF8..=0xCFF;

/// AMD's FCH: the SMBus host controllers at 0xB00 and 0xB20, which are not a PCI BAR, and the
/// 0xC00 block of its index/data pairs - PCI interrupt routing (0xC00/0xC01), BIOS RAM
/// (0xCD4/0xCD5), power management (0xCD6/0xCD7, which also moves the SMBus) - and 0xCF9.
pub const AMD_FCH_PORTS: [RangeInclusive<u16>; 2] = [0xB00..=0xB3F, 0xC00..=0xCFF];

/// Which I/O ports the root side touches. Port access has no per-device lock in the kernel, so
/// what it may reach is decided here, by what Roch CPU needs:
///
/// * **bytes** at the Super I/O configuration pairs (0x2E/0x2F, 0x4E/0x4F), unless a kernel
///   hwmon driver owns the chip; what a data write there may do is [`ConfigWrites`]' business;
/// * **bytes** at offsets 4-6 of each hardware-monitor window the helper read from the Super
///   I/O itself at start-up (`monitor_bases`): page, index and data for MSI's Nuvoton EC, index
///   and data for ITE and banked Nuvoton. Only those windows: offsets 4-6 of every block was too
///   wide, reaching Intel's OC watchdog at PMBASE+0x54 (enable bit 14 arms a reset), SMI_STS
///   and DEVACT_STS among others;
/// * a **dword read** of the ACPI PM timer the FADT names, for the BCLK measurement;
///
/// minus, whatever the rules above say, every range in `denied`: the PCI configuration ports,
/// the ACPI fixed-hardware blocks the FADT lists in either of its address forms, the whole
/// 256-byte power-management block PM1a's events open (Intel's PMBASE block holds the OC
/// watchdog, SMI and TCO registers), AMD's FCH ports, and the SMBus controllers' windows, so
/// the PMIC and SPD rules in `smbus_is_allowed` cannot be bypassed through ports. A learned
/// window that overlaps any of them is dropped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortPolicy {
    pm_timer: Option<u16>,
    superio_config: bool,
    monitor_bases: Vec<u16>,
    denied: Vec<RangeInclusive<u16>>,
}

impl PortPolicy {
    /// The policy for a machine: its FADT (`None` when unreadable), the I/O windows its SMBus
    /// controllers and ACPI claim, whether the SMBus controller is AMD's FCH, and the Super I/O's
    /// hardware-monitor bases as read at start-up (`None`: a kernel driver owns the Super I/O).
    pub fn new(
        fadt: Option<&[u8]>,
        claimed: Vec<RangeInclusive<u16>>,
        amd_fch: bool,
        superio: Option<Vec<u16>>,
    ) -> PortPolicy {
        let mut denied = vec![PCI_CONFIG_PORTS];
        denied.extend(claimed);
        if amd_fch {
            denied.extend(AMD_FCH_PORTS);
        }
        let mut pm_timer = None;
        if let Some(fadt) = fadt {
            denied.extend(acpi_register_blocks(fadt));
            let (port, _, _) = super::bclk_meter::parse_fadt(Some(fadt));
            pm_timer = (port != 0).then_some(port);
        }
        let mut policy = PortPolicy {
            pm_timer,
            superio_config: superio.is_some(),
            monitor_bases: Vec::new(),
            denied,
        };
        policy.monitor_bases = superio
            .unwrap_or_default()
            .into_iter()
            .filter(|&base| {
                (0x200..=0xFFF0).contains(&base) && !policy.overlaps_denied(base + 4, base + 6)
            })
            .collect();
        policy
    }

    fn overlaps_denied(&self, first: u16, last: u16) -> bool {
        self.denied
            .iter()
            .any(|r| first <= *r.end() && last >= *r.start())
    }

    pub fn allows(&self, port: u16, width: u8, write: bool) -> bool {
        if !matches!(width, 1 | 2 | 4) {
            return false;
        }
        // A dword at 0xFFFE would run past the top of the port space (and wrap to 0x0000).
        let Some(last) = port.checked_add(width as u16 - 1) else {
            return false;
        };
        if width == 4 {
            return !write && self.pm_timer == Some(port);
        }
        if width != 1 || self.overlaps_denied(port, last) {
            return false;
        }
        self.superio_config && CONFIG_PORTS.contains(&port)
            || self
                .monitor_bases
                .iter()
                .any(|&base| (base + 4..=base + 6).contains(&port))
    }
}

/// What a write to a Super I/O configuration pair may do: choose a register (any byte to the
/// index port, which is also how the unlock keys go in), choose a logical device (a data write
/// while the index is 0x07), or leave configuration mode the ITE way (0x02 written to register
/// 0x02; its bit 0 would reset every logical device instead). Any other data write reprograms the
/// chip: registers 0x60/0x61 move a device's I/O window - the hardware monitor's onto a power
/// management register, say, for the next helper to learn as a window.
///
/// Tracked per helper, which is why only one helper runs at a time (`linux::direct`): a second
/// one's client could move the index between this one's index and data writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ConfigWrites {
    index: [Option<u8>; 2],
}

impl ConfigWrites {
    pub fn permits(&mut self, port: u16, value: u8) -> bool {
        let pair = match port {
            0x2E | 0x2F => 0,
            0x4E | 0x4F => 1,
            _ => return true,
        };
        if port & 1 == 0 {
            self.index[pair] = Some(value);
            return true;
        }
        match self.index[pair] {
            Some(0x07) => true,
            Some(0x02) => value == 0x02,
            _ => false,
        }
    }
}

/// Single-byte port access, for reading the Super I/O's configuration.
pub trait PortIo {
    fn inb(&mut self, port: u16) -> u8;
    fn outb(&mut self, port: u16, value: u8);
}

fn config_read(io: &mut dyn PortIo, port: u16, register: u8) -> u8 {
    io.outb(port, register);
    io.inb(port + 1)
}

/// The I/O base of logical device `ldn` (registers 0x60/0x61), when it reads back the same twice.
fn window_base(io: &mut dyn PortIo, port: u16, ldn: u8) -> Option<u16> {
    io.outb(port, 0x07);
    io.outb(port + 1, ldn);
    let mut read =
        || ((config_read(io, port, 0x60) as u16) << 8) | config_read(io, port, 0x61) as u16;
    let (first, again) = (read(), read());
    (first == again && first != 0 && first != 0xFFFF).then_some(first)
}

/// The hardware-monitor windows of the Super I/O chips at 0x2E and 0x4E, read with the same
/// unlock, register and lock sequences `SuperIo` detects them with: Nuvoton (keys 0x87 0x87,
/// logical device 0x0B, 0xAA to leave), then ITE (keys 0x87 0x01 0x55 and 0x55 or 0xAA,
/// logical device 0x04, 0x02 = 0x02 to leave). The caller holds the ISA bus lock.
pub fn monitor_bases(io: &mut dyn PortIo) -> Vec<u16> {
    let mut bases = Vec::new();
    for port in [0x2Eu16, 0x4E] {
        io.outb(port, 0x87);
        io.outb(port, 0x87);
        let chip = ((config_read(io, port, 0x20) as u16) << 8) | config_read(io, port, 0x21) as u16;
        if SuperIo::identify_nuvoton(chip).0 != SuperIoKind::None {
            let base = window_base(io, port, 0x0B);
            io.outb(port, 0xAA);
            bases.extend(base);
            continue;
        }
        io.outb(port, 0xAA);

        for key in [0x87, 0x01, 0x55, if port == 0x2E { 0x55 } else { 0xAA }] {
            io.outb(port, key);
        }
        let chip = ((config_read(io, port, 0x20) as u16) << 8) | config_read(io, port, 0x21) as u16;
        let base = matches!(chip & 0xFF00, 0x8600 | 0x8700)
            .then(|| window_base(io, port, 0x04))
            .flatten();
        io.outb(port, 0x02);
        io.outb(port + 1, 0x02);
        bases.extend(base);
    }
    bases
}

/// The I/O register blocks of the ACPI fixed hardware in a FADT: PM1a/b event and control, PM2
/// control, the PM timer, GPE0/1, the reset register and a hardware-reduced platform's sleep
/// registers. Every block in both of its address forms, the 32-bit field and the 64-bit generic
/// address in system I/O space: firmware can fill in both, differently, and the kernel uses one
/// of them. Plus the 256-byte block PM1a's event registers open, which on Intel is the whole
/// PMBASE block (the OC watchdog at +0x54, SMI_STS at +0x34, DEVACT_STS at +0x44, TCO on older
/// chipsets) and on AMD the 0x800 ACPI block.
pub fn acpi_register_blocks(fadt: &[u8]) -> Vec<RangeInclusive<u16>> {
    let u32_at = |o: usize| {
        fadt.get(o..o + 4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let byte_at = |o: usize| fadt.get(o).copied().unwrap_or(0);
    // A generic address structure: space (1 = system I/O), bit width, bit offset, access size,
    // address. `None` unless it is in I/O space.
    let gas = |o: usize| -> Option<(u64, u32)> {
        let b = fadt.get(o..o + 12)?;
        let address = u64::from_le_bytes(b[4..12].try_into().ok()?);
        (b[0] == 1 && address != 0).then_some((address, (b[1] as u32).div_ceil(8)))
    };
    // (32-bit block field, length field, 64-bit GAS field) per block; PM1a_EVT_BLK first.
    let blocks: [(usize, usize, usize); 8] = [
        (56, 88, 148), // PM1a_EVT_BLK
        (60, 88, 160), // PM1b_EVT_BLK
        (64, 89, 172), // PM1a_CNT_BLK: SLP_TYP and SLP_EN, the soft-off switch
        (68, 89, 184), // PM1b_CNT_BLK
        (72, 90, 196), // PM2_CNT_BLK
        (76, 91, 208), // PM_TMR_BLK
        (80, 92, 220), // GPE0_BLK
        (84, 93, 232), // GPE1_BLK
    ];
    let mut ranges = Vec::new();
    let mut push = |address: u64, length: u32| {
        if address == 0 || address > 0xFFFF {
            return;
        }
        let end = (address + length.max(1) as u64 - 1).min(0xFFFF);
        ranges.push(address as u16..=end as u16);
    };
    for (n, (legacy, length, extended)) in blocks.into_iter().enumerate() {
        let length = byte_at(length) as u32;
        let addresses = [
            Some((u32_at(legacy) as u64, length)),
            gas(extended).map(|(address, bytes)| (address, length.max(bytes))),
        ];
        for (address, bytes) in addresses.into_iter().flatten() {
            push(address, bytes);
            if n == 0 && address != 0 {
                // The power-management block it opens, from its 256-byte boundary.
                push(address & !0xFF, 0x100);
            }
        }
    }
    // RESET_REG: the register a write of RESET_VALUE to reboots the machine.
    if let Some((address, bytes)) = gas(116) {
        push(address, bytes);
    }
    // SLEEP_CONTROL_REG and SLEEP_STATUS_REG of a hardware-reduced platform.
    for o in [244, 256] {
        if let Some((address, bytes)) = gas(o) {
            push(address, bytes);
        }
    }
    ranges
}

/// The I/O-space lines of a sysfs `resource` file: `start end flags` in hex, one per BAR, with
/// IORESOURCE_IO (0x100) set in the flags for a port range.
pub fn io_windows(resource: &str) -> Vec<RangeInclusive<u16>> {
    resource
        .lines()
        .filter_map(|line| {
            let mut fields = line
                .split_whitespace()
                .map(|f| u64::from_str_radix(f.trim_start_matches("0x"), 16).ok());
            let (start, end, flags) = (fields.next()??, fields.next()??, fields.next()??);
            (flags & 0x100 != 0 && start != 0 && start <= end && end <= 0xFFFF)
                .then_some(start as u16..=end as u16)
        })
        .collect()
}

/// The `/proc/ioports` ranges the kernel holds for an SMBus controller (`0b00-0b07 :
/// piix4_smbus`, `efa0-efbf : i801_smbus`), the TCO watchdog (`iTCO_wdt`) or the ACPI fixed
/// hardware (`ACPI PM1a_CNT_BLK`, which names the address form the kernel actually uses), at any
/// nesting depth. The addresses are real only when root reads the file.
pub fn claimed_ioports(ioports: &str) -> Vec<RangeInclusive<u16>> {
    ioports
        .lines()
        .filter_map(|line| {
            let (range, owner) = line.trim().split_once(" : ")?;
            let lower = owner.to_ascii_lowercase();
            if !(lower.contains("smbus") || lower.contains("tco") || owner.starts_with("ACPI")) {
                return None;
            }
            let (start, end) = range.split_once('-')?;
            let (start, end) = (
                u16::from_str_radix(start, 16).ok()?,
                u16::from_str_radix(end, 16).ok()?,
            );
            (start != 0 && start <= end).then_some(start..=end)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A FADT with Intel's usual ACPI blocks: PMBASE 0x1800 (PM1a event 0x1800, control 0x1804,
    /// PM2 0x1850, timer 0x1808, GPE0 0x1860) and the reset register at 0xCF9.
    fn intel_fadt() -> Vec<u8> {
        let mut f = vec![0u8; 276];
        let put32 =
            |f: &mut Vec<u8>, o: usize, v: u32| f[o..o + 4].copy_from_slice(&v.to_le_bytes());
        put32(&mut f, 56, 0x1800);
        put32(&mut f, 64, 0x1804);
        put32(&mut f, 72, 0x1850);
        put32(&mut f, 76, 0x1808);
        put32(&mut f, 80, 0x1860);
        f[88..94].copy_from_slice(&[4, 2, 1, 4, 0x20, 0]);
        put32(&mut f, 112, 1 << 8); // 32-bit timer
        f[116] = 1; // RESET_REG in system I/O, 8 bits, at 0xCF9
        f[117] = 8;
        f[120..128].copy_from_slice(&0xCF9u64.to_le_bytes());
        f
    }

    /// Intel: an i801 at 0xEFA0, an ITE whose hardware monitor sits at 0xA40.
    fn intel_policy() -> PortPolicy {
        PortPolicy::new(
            Some(&intel_fadt()),
            std::iter::once(0xEFA0..=0xEFBF).collect(),
            false,
            Some(vec![0xA40]),
        )
    }

    #[test]
    fn reset_ports_and_the_pci_selector_are_never_reachable() {
        let p = intel_policy();
        for port in [0x64u16, 0x92, 0xCF8, 0xCF9, 0xCFC, 0x70, 0x80, 0x62, 0x66] {
            assert!(
                !p.allows(port, 1, true) && !p.allows(port, 1, false),
                "port 0x{port:X}"
            );
        }
        // A dword at 0xCF6 would reach 0xCF9.
        assert!(!p.allows(0xCF6, 4, false));
        for port in [0x2Eu16, 0x2F, 0x4E, 0x4F] {
            assert!(p.allows(port, 1, true), "port 0x{port:X}");
        }
        assert!(!p.allows(0x2E, 2, false));
    }

    #[test]
    fn only_the_learned_monitor_window_is_reachable() {
        let p = intel_policy();
        for port in [0xA44u16, 0xA45, 0xA46] {
            assert!(
                p.allows(port, 1, true) && p.allows(port, 1, false),
                "port 0x{port:X}"
            );
        }
        // The rest of its block, other widths, and the same offsets of any other block.
        for port in [0xA40u16, 0xA42, 0xA43, 0xA47, 0x295, 0x296, 0xA25, 0x1F5] {
            assert!(!p.allows(port, 1, false), "port 0x{port:X}");
        }
        assert!(!p.allows(0xA44, 2, false) && !p.allows(0xA44, 4, false));
        // MSI's Nuvoton EC at 0xA20: page, index and data.
        let msi = PortPolicy::new(Some(&intel_fadt()), Vec::new(), false, Some(vec![0xA20]));
        assert!(
            [0xA24u16, 0xA25, 0xA26]
                .iter()
                .all(|&port| msi.allows(port, 1, true))
        );
    }

    #[test]
    fn the_pmbase_block_is_out_of_reach_whatever_window_is_learned() {
        // Learned windows that would land on PMC registers (a Super I/O window moved there) are
        // dropped: OC_WDT_CTL at PMBASE+0x54 arms a watchdog reset.
        let p = PortPolicy::new(
            Some(&intel_fadt()),
            Vec::new(),
            false,
            Some(vec![0x1850, 0x1830, 0x1840, 0xA40]),
        );
        for port in [
            0x1854u16, 0x1855, 0x1856, 0x1834, 0x1835, 0x1844, 0x1845, 0x18F4,
        ] {
            assert!(!p.allows(port, 1, true), "port 0x{port:X}");
        }
        assert!(p.allows(0xA45, 1, true), "the real window must survive");
        // A window below 0x200 never was reachable.
        assert!(
            !PortPolicy::new(Some(&intel_fadt()), Vec::new(), false, Some(vec![0x100]))
                .allows(0x105, 1, false)
        );
    }

    #[test]
    fn the_pm_timer_is_readable_and_nothing_else_of_acpi() {
        let p = intel_policy();
        assert!(p.allows(0x1808, 4, false));
        assert!(!p.allows(0x1808, 4, true));
        // PM1a_CNT's high byte holds SLP_EN: one byte there powers the machine off.
        for port in [0x1804u16, 0x1805, 0x1800, 0x1802, 0x1850, 0x1864, 0x1865] {
            assert!(!p.allows(port, 1, true), "port 0x{port:X}");
        }
        // No FADT: no timer; a learned window still works.
        let blind = PortPolicy::new(None, Vec::new(), false, Some(vec![0xA40]));
        assert!(!blind.allows(0x1808, 4, false) && blind.allows(0xA45, 1, false));
    }

    #[test]
    fn a_kernel_owned_super_io_is_left_alone() {
        let p = PortPolicy::new(Some(&intel_fadt()), Vec::new(), false, None);
        for port in [0x2Eu16, 0x2F, 0x4E, 0x4F, 0xA45] {
            assert!(!p.allows(port, 1, false), "port 0x{port:X}");
        }
    }

    #[test]
    fn smbus_controllers_and_amd_fch_ports_cannot_be_reached() {
        let p = intel_policy();
        for port in 0xEFA0u16..=0xEFBF {
            assert!(!p.allows(port, 1, true), "port 0x{port:X}");
        }
        // A learned window inside an SMBus controller's is dropped too.
        let inside = PortPolicy::new(
            Some(&intel_fadt()),
            vec![0xEFA0..=0xEFBF, 0xF000..=0xF01F],
            false,
            Some(vec![0xEFA0]),
        );
        assert!(!inside.allows(0xEFA5, 1, true));
        let amd = PortPolicy::new(
            Some(&intel_fadt()),
            Vec::new(),
            true,
            Some(vec![0xB00, 0xC50, 0xCD0, 0xA40]),
        );
        for port in [
            0xB04u16, 0xB05, 0xB06, 0xB24, 0xB25, 0xB26, 0xC54, 0xCD4, 0xCD5, 0xCD6, 0xCD7,
        ] {
            assert!(!amd.allows(port, 1, true), "port 0x{port:X}");
        }
        assert!(amd.allows(0xA45, 1, true));
    }

    #[test]
    fn the_top_of_the_port_space_does_not_wrap() {
        let p = PortPolicy {
            pm_timer: Some(0xFFFE),
            superio_config: true,
            monitor_bases: Vec::new(),
            denied: Vec::new(),
        };
        assert!(
            !p.allows(0xFFFE, 4, false)
                && !p.allows(0xFFFF, 4, false)
                && !p.allows(0xFFFF, 2, false)
        );
        assert!(!p.allows(0x2E, 3, true));
        // A base so high its window would overflow is never learned.
        assert!(
            PortPolicy::new(None, Vec::new(), false, Some(vec![0xFFFC]))
                .monitor_bases
                .is_empty()
        );
    }

    #[test]
    fn acpi_blocks_parse_in_both_address_forms() {
        let blocks = acpi_register_blocks(&intel_fadt());
        for r in [
            0x1800..=0x1803,
            0x1800..=0x18FF,
            0x1804..=0x1805,
            0x1850..=0x1850,
            0x1808..=0x180B,
            0x1860..=0x187F,
            0xCF9..=0xCF9,
        ] {
            assert!(blocks.contains(&r), "{r:X?} in {blocks:X?}");
        }
        // AMD style: only the 64-bit generic addresses filled in.
        let mut f = vec![0u8; 244];
        f[172] = 1;
        f[173] = 16;
        f[176..184].copy_from_slice(&0x804u64.to_le_bytes());
        assert_eq!(acpi_register_blocks(&f), vec![0x804..=0x805]);
        // Both filled in, differently: the kernel may use either, so both are refused.
        let mut both = intel_fadt();
        both[172] = 1;
        both[173] = 16;
        both[176..184].copy_from_slice(&0x2004u64.to_le_bytes());
        both[148] = 1;
        both[149] = 32;
        both[152..160].copy_from_slice(&0x2000u64.to_le_bytes());
        let blocks = acpi_register_blocks(&both);
        for r in [
            0x1804..=0x1805,
            0x2004..=0x2005,
            0x2000..=0x2003,
            0x2000..=0x20FF,
        ] {
            assert!(blocks.contains(&r), "{r:X?} in {blocks:X?}");
        }
        let p = PortPolicy::new(Some(&both), Vec::new(), false, Some(vec![0xA40]));
        assert!(!p.allows(0x2005, 1, true) && !p.allows(0x2054, 1, true));
    }

    #[test]
    fn claimed_ranges_parse() {
        let resource = "0x0000000000000000 0x0000000000000000 0x0000000000000000\n\
                        0x000000000000efa0 0x000000000000efbf 0x0000000000040101\n\
                        0x0000006000000000 0x00000060000000ff 0x0000000000140204\n";
        assert_eq!(io_windows(resource), vec![0xEFA0..=0xEFBF]);
        let ioports = "0000-0cf7 : PCI Bus 0000:00\n  0400-041f : iTCO_wdt\n  0a40-0a4f : pnp 00:01\n\
                       0b00-0b07 : piix4_smbus\n  0cf8-0cff : PCI conf1\n  1804-1805 : ACPI PM1a_CNT_BLK\n\
                       efa0-efbf : 0000:00:1f.4\n    efa0-efbf : i801_smbus\n";
        assert_eq!(
            claimed_ioports(ioports),
            vec![
                0x400..=0x41F,
                0xB00..=0xB07,
                0x1804..=0x1805,
                0xEFA0..=0xEFBF
            ]
        );
    }

    #[test]
    fn configuration_writes_only_select_a_device_or_leave() {
        let mut w = ConfigWrites::default();
        // Nothing selected yet: no data write.
        assert!(!w.permits(0x2F, 0x04));
        // The keys and a register choice go to the index port.
        assert!(
            [0x87u8, 0x01, 0x55, 0x55, 0x20]
                .iter()
                .all(|&k| w.permits(0x2E, k))
        );
        assert!(!w.permits(0x2F, 0x00), "a write to the chip ID register");
        assert!(
            w.permits(0x2E, 0x07) && w.permits(0x2F, 0x04),
            "selecting the hardware monitor"
        );
        // Moving the window: refused.
        assert!(w.permits(0x2E, 0x60) && !w.permits(0x2F, 0x18));
        assert!(w.permits(0x2E, 0x61) && !w.permits(0x2F, 0x50));
        // ITE's exit only as 0x02; 0x01 would reset every logical device.
        assert!(w.permits(0x2E, 0x02) && w.permits(0x2F, 0x02) && !w.permits(0x2F, 0x01));
        // Each pair keeps its own index.
        assert!(w.permits(0x4E, 0x07) && w.permits(0x4F, 0x0B));
        assert!(w.permits(0x2E, 0x30) && !w.permits(0x2F, 0x01) && w.permits(0x4F, 0x0B));
    }

    /// One Super I/O on a configuration pair, as far as the window read goes: the unlock keys,
    /// the chip ID, the logical device select and each device's base.
    struct FakeChip {
        port: u16,
        keys: Vec<u8>,
        id: u16,
        bases: Vec<(u8, u16)>,
        unlocked: bool,
        seen: Vec<u8>,
        index: u8,
        ldn: u8,
        writes: Vec<(u16, u8)>,
    }

    impl FakeChip {
        fn new(port: u16, keys: &[u8], id: u16, bases: &[(u8, u16)]) -> FakeChip {
            FakeChip {
                port,
                keys: keys.to_vec(),
                id,
                bases: bases.to_vec(),
                unlocked: false,
                seen: Vec::new(),
                index: 0,
                ldn: 0,
                writes: Vec::new(),
            }
        }
    }

    impl PortIo for FakeChip {
        fn inb(&mut self, port: u16) -> u8 {
            if port != self.port + 1 || !self.unlocked {
                return 0xFF;
            }
            let base = self
                .bases
                .iter()
                .find(|b| b.0 == self.ldn)
                .map_or(0xFFFF, |b| b.1);
            match self.index {
                0x20 => (self.id >> 8) as u8,
                0x21 => self.id as u8,
                0x60 => (base >> 8) as u8,
                0x61 => base as u8,
                _ => 0,
            }
        }
        fn outb(&mut self, port: u16, value: u8) {
            self.writes.push((port, value));
            if port == self.port {
                if !self.unlocked {
                    self.seen.push(value);
                    if self.seen.ends_with(&self.keys) {
                        self.unlocked = true;
                    }
                } else if value == 0xAA && self.keys == [0x87, 0x87] {
                    self.unlocked = false;
                } else {
                    self.index = value;
                }
            } else if port == self.port + 1 && self.unlocked {
                match self.index {
                    0x07 => self.ldn = value,
                    0x02 if value & 0x02 != 0 => self.unlocked = false,
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn the_helper_reads_the_window_the_chip_decodes() {
        // The X870 AORUS TACHYON ICE's IT8696E: hardware monitor (LDN 4) at 0xA40.
        let mut ite = FakeChip::new(
            0x2E,
            &[0x87, 0x01, 0x55, 0x55],
            0x8696,
            &[(0x04, 0x0A40), (0x07, 0x0A00)],
        );
        assert_eq!(monitor_bases(&mut ite), vec![0x0A40]);
        assert!(!ite.unlocked, "left in configuration mode");
        // Every data write it made selected a device or left configuration mode.
        let mut guard = ConfigWrites::default();
        assert!(
            ite.writes
                .iter()
                .all(|&(port, value)| guard.permits(port, value)),
            "{:X?}",
            ite.writes
        );

        // MSI's NCT6687D at 0x4E: hardware monitor (LDN 0x0B) at 0xA20.
        let mut nuvoton = FakeChip::new(0x4E, &[0x87, 0x87], 0xD592, &[(0x0B, 0x0A20)]);
        assert_eq!(monitor_bases(&mut nuvoton), vec![0x0A20]);
        assert!(!nuvoton.unlocked);

        // Nothing answering: nothing learned.
        let mut absent = FakeChip::new(0x2E, &[0x12, 0x34], 0x8696, &[(0x04, 0x0A40)]);
        assert!(monitor_bases(&mut absent).is_empty());
    }
}
