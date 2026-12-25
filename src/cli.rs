//! The diagnostic command-line switches. Run with no arguments the program is a window; the
//! switches exist for reporting a board that misbehaves and for porting to hardware this has
//! not seen.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::hw::amd_smu::{AmdSmu, SmuStatus};
use crate::hw::asus_audit;
use crate::hw::asus_board_control::AsusBoardControl;
use crate::hw::bclk_controller::BclkController;
use crate::hw::ddr5_dimm::Ddr5Dimm;
use crate::hw::ec_clock_gen::EcClockGen;
use crate::hw::ec_mailbox::EcMailbox;
use crate::hw::hypervisor_restrictions;
use crate::hw::intel_audit;
use crate::hw::intel_cpu::IntelCpu;
use crate::hw::native::{self, app_dir};
use crate::hw::oc_mailbox::{OcMailbox, VfDomainSettings};
use crate::hw::smbus_i801::SmbusI801;
use crate::hw::super_io::NamedMutex;
use crate::model::hardware_model::{HardwareModel, energy_delta};

/// `println!` that never panics. Rust's `println!` panics when stdout is a pipe whose reader has
/// gone (`roch-cpu --bclk-set 101 | Select-Object -First 3`), and several switches print between a
/// hardware write and its restore - a panic there would leave the test value in place. .NET's
/// console ignored those errors; so do these.
macro_rules! out {
    () => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout()); }};
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stdout(), $($t)*); }};
}

/// `eprintln!` that never panics; see `out!`.
macro_rules! err {
    ($($t:tt)*) => {{ use std::io::Write as _; let _ = writeln!(std::io::stderr(), $($t)*); }};
}

fn eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn arg_or(args: &[String], i: usize, default: PathBuf) -> PathBuf {
    args.get(i).map(PathBuf::from).unwrap_or(default)
}

/// Writes a report and says where, once per file: several switches print nothing else, and a
/// report that lands silently beside the program looks like a switch that did nothing.
fn write_file(path: &Path, text: &str) {
    static ANNOUNCED: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());
    match std::fs::write(path, native_newlines(text).as_ref()) {
        Ok(()) => {
            let mut seen = ANNOUNCED.lock().unwrap_or_else(|e| e.into_inner());
            if !seen.iter().any(|p| p == path) {
                seen.push(path.to_path_buf());
                out!("Written to {}", path.display());
            }
        }
        Err(e) => err!("Could not write {}: {e}", path.display()),
    }
}

/// For the checks that write their report as they go and print nothing: says where it is, and on a
/// failure what its last line says.
fn reported(path: &Path, run: impl FnOnce(&Path) -> i32) -> i32 {
    let code = run(path);
    if let Ok(text) = std::fs::read_to_string(path) {
        if code != 0
            && let Some(line) = text.lines().rev().find(|l| !l.trim().is_empty())
        {
            out!("{line}");
        }
        out!("Written to {}", path.display());
    }
    code
}

fn append_file(path: &Path, text: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(native_newlines(text).as_bytes());
    }
}

/// The reports are put together with CRLF, as .NET's `AppendLine` wrote them on Windows. Elsewhere
/// the carriage returns only show up as `^M` in an editor or a diff.
fn native_newlines(text: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) { text.into() } else { text.replace("\r\n", "\n").into() }
}

fn parse_f64(s: &str) -> Option<f64> {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

fn parse_u32(s: &str) -> Option<u32> {
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => s.parse().ok(),
    }
}

/// A model with the log routed to stderr, as most diagnostic modes use.
fn model_logging_to_stderr() -> HardwareModel {
    let hw = HardwareModel::new();
    hw.on_log(|m| err!("{m}"));
    hw.initialize();
    hw
}

fn model_quiet() -> HardwareModel {
    let hw = HardwareModel::new();
    hw.initialize();
    hw
}

/// Busy threads used to load the P-cores during the voltage tests.
struct Load {
    stop: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Load {
    fn start(n: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..n.max(1))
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
        Self { stop, threads }
    }

    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads {
            let _ = t.join();
        }
    }
}

fn p_core_count(cpu: &IntelCpu) -> usize {
    cpu.logical_cpus().iter().filter(|c| c.is_p_core).count().max(1)
}

/// Where reports go: beside the program on Windows (the release is a portable folder); on Linux
/// the program usually sits somewhere read-only (or root's, under sudo), so the current directory.
fn report_dir() -> PathBuf {
    #[cfg(windows)]
    let dir = app_dir();
    #[cfg(not(windows))]
    let dir = std::env::current_dir().unwrap_or_else(|_| app_dir());
    dir
}

pub fn run(args: &[String]) -> i32 {
    let a0 = args[0].as_str();
    let dir = report_dir();

    if matches!(a0, "--help" | "-h" | "/?") {
        return help();
    }
    if matches!(a0, "--version" | "-V") {
        out!("Roch CPU {}", crate::APP_VERSION);
        return 0;
    }
    if eq(a0, "--probe") {
        return probe(&arg_or(args, 1, dir.join("probe.txt")));
    }
    if eq(a0, "--write-test") {
        return crate::write_test::run(&arg_or(args, 1, dir.join("write-test.txt")));
    }
    if eq(a0, "--core-offset-probe") {
        return core_offset_probe();
    }
    if eq(a0, "--core-ceiling-probe") {
        return core_ceiling_probe();
    }
    if eq(a0, "--mailbox-scan") {
        return mailbox_scan(&arg_or(args, 1, dir.join("mailbox-scan.txt")));
    }
    if eq(a0, "--intel-audit") {
        return reported(&arg_or(args, 1, dir.join("intel-audit.txt")), intel_audit::run);
    }
    if a0 == "--asus-audit" || a0 == "--asus-bclk-validate" {
        return reported(&dir.join("asus-audit.txt"), |p| asus_audit::run(p, a0 == "--asus-bclk-validate"));
    }
    if a0 == "--asus-voltage-validate" {
        return reported(&dir.join("asus-voltage-validation.txt"), asus_audit::validate_voltage);
    }
    if a0 == "--asus-ring-voltage-validate" {
        return reported(&dir.join("asus-ring-voltage-validation.txt"), asus_audit::validate_ring_voltage);
    }
    if args.len() > 2 && a0 == "--asus-rail-validate" {
        let id = match args[1].as_str() {
            "sa" => AsusBoardControl::SA_ID,
            "l2" => AsusBoardControl::L2_ID,
            _ => 0,
        };
        let Some(volts) = parse_f64(&args[2]) else {
            out!("'{}' is not a number", args[2]);
            return 1;
        };
        return reported(&dir.join(format!("asus-{}-validation.txt", args[1])), |p| asus_audit::validate_rail(p, id, volts));
    }
    if args.len() > 1 && eq(a0, "--intel-validate") {
        let Some(volts) = parse_f64(&args[1]) else {
            out!("'{}' is not a number", args[1]);
            return 1;
        };
        return reported(&dir.join("intel-validation.txt"), |p| intel_audit::validate(p, volts));
    }
    if eq(a0, "--ring-validate") {
        return reported(&dir.join("ring-validation.txt"), intel_audit::validate_ring);
    }
    if args.len() > 1 && eq(a0, "--ecore-validate") {
        let Ok(target) = args[1].parse::<i32>() else {
            out!("'{}' is not a number", args[1]);
            return 1;
        };
        return reported(&dir.join("ecore-validation.txt"), |p| intel_audit::validate_e_core(p, target));
    }
    if eq(a0, "--windows-audit") {
        let (restrictions, status) = hypervisor_restrictions::read_current_boot();
        let mut lines = vec![
            status,
            hypervisor_restrictions::voltage_block_reason(&restrictions)
                .unwrap_or_else(|| "No voltage restriction confirmed by the log.".into()),
        ];
        for r in &restrictions {
            lines.push(format!(
                "{} MSR 0x{:X} write={} driver={}",
                intel_audit::utc_o(&r.time_utc),
                r.register,
                if r.is_write { "True" } else { "False" },
                r.driver
            ));
        }
        write_file(&dir.join("windows-audit.txt"), &(lines.join("\r\n") + "\r\n"));
        return 0;
    }
    if eq(a0, "--pm-dump") {
        return pm_dump(&arg_or(args, 1, dir.join("pmtable.txt")));
    }
    if args.len() > 2 && eq(a0, "--smu") {
        return smu_command(&args[1..]);
    }
    if args.len() > 2 && eq(a0, "--apply") {
        return apply_settings(&args[1..]);
    }
    if args.len() > 1 && eq(a0, "--smn") {
        let count = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(16);
        return smn_dump(&args[1], count);
    }
    if eq(a0, "--smb-regs") {
        let hw = model_quiet();
        let Some(bus) = hw.smbus() else {
            out!("no SMBus");
            return 1;
        };
        // The fixed seven first, so a file keeps its layout, then the modules found elsewhere (a board
        // with four slots has its second pair at 0x49/0x51 and 0x4B/0x53).
        let mut addrs: Vec<u8> = vec![0x44, 0x48, 0x4A, 0x50, 0x52, 0x70, 0x72];
        for dimm in hw.dimms() {
            for a in [dimm.pmic_address(), dimm.spd_address()] {
                if a != 0 && !addrs.contains(&a) {
                    addrs.push(a);
                }
            }
        }
        let mut out = Vec::new();
        let mut listed = Vec::new();
        for &a in &addrs {
            let values: Vec<Option<u8>> = (0..=255u8).map(|r| bus.read_byte(a, r)).collect();
            let answered = values.iter().any(Option::is_some);
            listed.push(format!("0x{a:02X}{}", if answered { "" } else { " (no answer)" }));
            out.extend(values.iter().map(|v| v.unwrap_or(0xEE)));
        }
        let _ = std::fs::write(args.get(1).map(String::as_str).unwrap_or("smb.bin"), &out);
        let vcore = hw.super_io().and_then(|s| s.read_vcore());
        out!(
            "dumped {} addresses x 256 regs, in this order: {}; Vcore {} V",
            addrs.len(),
            listed.join(", "),
            vcore.map(|v| format!("{v:.3}")).unwrap_or_default()
        );
        return 0;
    }

    // NOTE: several EC modes that lived here are gone, and should not come back in that shape.
    //
    // The dump/peek/poke/watch modes polled the Super I/O EC as fast as the LPC path allowed,
    // to catch the order of the vendor tool's writes. That hard-reset this machine twice
    // (Kernel-Power 41): the NCT6687D also runs fan control and power sequencing, and
    // saturating it - especially while another tool holds the same ISA lock - hangs the board.
    // Do not reintroduce high-rate EC polling.
    //
    // --ec-capture, --ec-restore and --bclk-step went with them. Those were built on a reading
    // of the EC that turned out to be wrong: 0x463 taken for a doorbell with the parameter at
    // 0x470. 0x463 is the command, 0x460 is the doorbell, and 0x470 is the mailbox's write-data
    // register - which is why the vendor tool's value appeared there and why writing it alone
    // did nothing. See EcMailbox for what it actually is.

    if eq(a0, "--smbus-reset") {
        let hw = model_quiet();
        let Some(bus) = hw.smbus() else {
            out!("no SMBus");
            return 1;
        };
        // Recovery is Intel-specific: SSRESET lives in the PCH's HSTCFG register, and the
        // AMD (PIIX4) controller has no equivalent.
        let Some(bus9) = bus.as_any().downcast_ref::<SmbusI801>() else {
            out!(
                "SMBus recovery is only implemented for the Intel PCH controller; this system has {}.",
                bus.description()
            );
            return 1;
        };
        out!("soft reset : {}", bus9.reset().unwrap_or_else(|e| e.to_string()));
        out!("host reset : {}", bus9.hard_reset().unwrap_or_else(|e| e.to_string()));
        for attempt in 1..=3 {
            let found = Ddr5Dimm::probe(bus.clone());
            out!(
                "attempt {attempt}: {} DDR5 module(s) {}",
                found.len(),
                found.iter().map(|d| format!("{}@0x{:02X}", d.slot_name(), d.spd_address())).collect::<Vec<_>>().join(", ")
            );
            if !found.is_empty() {
                break;
            }
            let _ = bus9.reset();
            native::sleep_ms(300);
        }
        return 0;
    }

    if eq(a0, "--sio-ldn") {
        // Enumerate the Super I/O's logical devices and their I/O windows. Plain config-space
        // reads with the documented unlock/lock sequence - no polling, nothing written.
        let hw = model_quiet();
        let Some(drv) = hw.driver() else {
            out!("no driver");
            return 1;
        };
        // The configuration pair is shared with every other monitor (and on Linux with a kernel
        // hwmon driver, which the lock then refuses): an unlock sequence interleaved with theirs
        // leaves the chip in the wrong logical device for both.
        let isa = match NamedMutex::create(Some(r"Global\Access_ISABUS.HTP.Method")) {
            Ok(m) if m.wait(300) => m,
            _ => {
                out!(
                    "The Super I/O is busy (another monitor or a kernel driver holds it); nothing read."
                );
                return 1;
            }
        };
        let r: anyhow::Result<bool> = (|| {
            let mut answered = false;
            for port in [0x2Eu16, 0x4E] {
                let val = port + 1;
                let rd = |reg: u8| -> anyhow::Result<u8> {
                    drv.write_io_port_byte(port, reg)?;
                    drv.read_io_port_byte(val)
                };
                let wr = |reg: u8, v: u8| -> anyhow::Result<()> {
                    drv.write_io_port_byte(port, reg)?;
                    drv.write_io_port_byte(val, v)
                };
                // The keys and the way out `SuperIo` detects each maker's chip with: Nuvoton, then ITE.
                let last = if port == 0x2E { 0x55 } else { 0xAA };
                for (keys, ite) in [(&[0x87u8, 0x87][..], false), (&[0x87, 0x01, 0x55, last][..], true)] {
                    for &key in keys {
                        drv.write_io_port_byte(port, key)?;
                    }
                    let (id, rev) = (rd(0x20)?, rd(0x21)?);
                    let known = if ite { matches!(id, 0x86 | 0x87) } else { id != 0xFF && (id, rev) != (0, 0) };
                    if known {
                        answered = true;
                        out!("LPC 0x{port:02X}: chip 0x{id:02X}{rev:02X}");
                        for ldn in 0..=0x1Fu8 {
                            wr(0x07, ldn)?;
                            let active = rd(0x30)?;
                            let b0 = ((rd(0x60)? as u16) << 8) | rd(0x61)? as u16;
                            let b1 = ((rd(0x62)? as u16) << 8) | rd(0x63)? as u16;
                            if active == 0xFF && b0 == 0xFFFF {
                                continue;
                            }
                            if active == 0 && b0 == 0 && b1 == 0 {
                                continue;
                            }
                            out!("   LDN 0x{ldn:02X}  active={active:02X}  base0=0x{b0:04X}  base1=0x{b1:04X}");
                        }
                    }
                    if ite {
                        wr(0x02, 0x02)?;
                    } else {
                        drv.write_io_port_byte(port, 0xAA)?;
                    }
                    if known {
                        break;
                    }
                }
            }
            Ok(answered)
        })();
        let _ = isa.release();
        return match r {
            Ok(true) => 0,
            Ok(false) => {
                out!("No Super I/O answered at 0x2E or 0x4E.");
                1
            }
            Err(e) => {
                out!("{e}");
                1
            }
        };
    }

    if eq(a0, "--bclk-test") {
        let hw = model_quiet();
        let Some(meter) = hw.bclk().filter(|b| b.is_available()) else {
            out!("no BCLK meter");
            return 1;
        };
        // The other two read Intel's registers; Ryzen's TSC ticks at base clock x the P0 ratio.
        if let Some(amd) = hw.amd() {
            out!("Measuring BCLK from the TSC, the one way that works on AMD.");
            out!("  base ratio {}", amd.base_ratio());
            for _ in 0..3 {
                match meter.measure_bclk_mhz(amd.base_ratio(), 60) {
                    Ok(tsc) => out!("  TSC {:>8} MHz", format!("{tsc:.3}")),
                    Err(e) => out!("  {e}"),
                }
            }
            return 0;
        }
        let Some(cpu) = hw.cpu() else {
            out!("no CPU access");
            return 1;
        };
        out!("Comparing the two ways of measuring BCLK.");
        out!("  base ratio {}", cpu.base_ratio());
        for _ in 0..3 {
            let tsc = meter.measure_bclk_mhz(cpu.base_ratio(), 60).unwrap_or(f64::NAN);
            let core = meter.measure_bclk_from_core(cpu.first_p_thread(), 200).ok().flatten();
            let cycles = meter.measure_bclk_from_cycles(cpu.first_p_thread(), 150).ok().flatten();
            out!(
                "  TSC {:>8}   APERF/MPERF {:>8}   core cycles {:>8} MHz",
                format!("{tsc:.3}"),
                core.map(|v| format!("{v:.3}")).unwrap_or_default(),
                cycles.map(|v| format!("{v:.3}")).unwrap_or_default()
            );
        }
        return 0;
    }

    if eq(a0, "--clkgen") {
        let hw = model_logging_to_stderr();
        out!("{}", hw.super_io_status());
        let Some(sio) = hw.super_io().filter(|s| EcClockGen::is_supported(Some(s))) else {
            out!("no EC mailbox on this Super I/O");
            return 1;
        };
        let generator = EcClockGen::new(EcMailbox::new(sio));
        for _ in 0..3 {
            let blk = generator.read_block();
            let mhz = match (hw.cpu(), hw.bclk().filter(|b| b.is_available())) {
                (Some(c), Some(m)) => m.measure_bclk_from_cycles(c.first_p_thread(), 150).ok().flatten(),
                _ => None,
            };
            match blk {
                Err(e) => out!("  {e}"),
                Ok(None) => out!("  clock generator did not answer"),
                Ok(Some(b)) => out!(
                    "  {}   measured {} MHz",
                    EcClockGen::describe(&b),
                    mhz.map(|v| format!("{v:.3}")).unwrap_or_default()
                ),
            }
        }
        return 0;
    }

    if eq(a0, "--bclk-cal") || eq(a0, "--bclk-probe") || eq(a0, "--clkgen-dump") || eq(a0, "--bclk-set") {
        return bclk_tools(args);
    }

    if eq(a0, "--vdd2") {
        let hw = model_logging_to_stderr();
        let Some(rail) = hw.vdd2() else {
            out!("CPU VDD2 is not settable on this board");
            return 1;
        };
        out!("baseline: {}", rail.status());
        if args.len() < 2 {
            out!("usage: --vdd2 <volts>   (omit to just report)");
            return 0;
        }
        let Some(target) = parse_f64(&args[1]) else {
            out!("usage: --vdd2 <volts>   (omit to just report)");
            return 1;
        };
        let ok = rail.set_volts(target, Some(&|m: &str| out!("{m}"))).unwrap_or_else(|e| { out!("{e}"); false });
        out!("{}{}", if ok { "ok: " } else { "FAILED: " }, rail.status());
        return if ok { 0 } else { 1 };
    }

    if eq(a0, "--vcore-test") {
        return vcore_test(&arg_or(args, 1, dir.join("vcore.txt")));
    }

    if eq(a0, "--sio-dump") {
        let hw = model_logging_to_stderr();
        let mut sb = String::new();
        let _ = writeln!(sb, "{}", hw.super_io_status());
        if let Some(sio) = hw.super_io() {
            for (i, v) in sio.read_all() {
                let _ = writeln!(sb, "VIN{:<2} = {v:.3} V", i);
            }
        }
        write_file(&arg_or(args, 1, dir.join("sio.txt")), &crlf(&sb));
        return 0;
    }

    if eq(a0, "--smbus-scan") {
        return smbus_scan(&arg_or(args, 1, dir.join("smbus.txt")));
    }

    if eq(a0, "--vr-page1") {
        // The MSI core regulator's second output (PAGE 1). Not read-only: it selects PAGE 1 if
        // needed and puts the original PAGE back - two writes to the regulator's PAGE pointer.
        // Close other tools that drive the regulator (MSI Dragon Power) before running it.
        let hw = model_quiet();
        let Some(cv) = hw.core_voltage() else {
            out!("no MSI core regulator");
            return 1;
        };
        return match cv.read_page1_raw() {
            Ok(Some((mode, target, secondary))) => {
                out!(
                    "PAGE 1: mode register 0x{mode:04X} (mode {}), target {target} mV ({:.3} V), secondary {secondary} mV",
                    (mode >> 4) & 3,
                    target as f64 / 1000.0
                );
                0
            }
            Ok(None) => {
                out!("regulator is not on PAGE 1; nothing read (no page change attempted)");
                1
            }
            Err(e) => {
                out!("{e}");
                1
            }
        };
    }

    if eq(a0, "--vtest") {
        return voltage_test(&arg_or(args, 1, dir.join("vtest.txt")));
    }

    const TAKE_VALUES: [&str; 7] =
        ["--apply", "--smu", "--smn", "--bclk-set", "--intel-validate", "--ecore-validate", "--asus-rail-validate"];
    if TAKE_VALUES.iter().any(|o| eq(a0, o)) {
        out!("{a0} needs more after it. Run with --help for its form.");
        return 1;
    }
    out!("Unknown option {a0}. Run with --help for the list.");
    1
}

fn tf(b: bool) -> &'static str {
    if b { "True" } else { "False" }
}

/// .NET's `AppendLine` writes CRLF on Windows; the report files keep that.
fn crlf(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

fn bclk_tools(args: &[String]) -> i32 {
    let a0 = args[0].as_str();
    let hw = model_logging_to_stderr();
    let print = |m: &str| out!("{m}");

    if eq(a0, "--clkgen-dump") {
        let Some(sio) = hw.super_io().filter(|s| EcClockGen::is_supported(Some(s))) else {
            out!("no EC mailbox on this Super I/O");
            return 1;
        };
        // Read-only sweep of the clock generator, to find what else on it moves with the
        // base clock. Word reads overlap by a byte, so the low byte of each is the map.
        let gen_d = EcMailbox::new(sio);
        let from = args.get(1).and_then(|s| i32::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()).unwrap_or(0x00);
        let to = args.get(2).and_then(|s| i32::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()).unwrap_or(0xFF);
        out!("clock generator 0x{:02X}, registers 0x{from:02X}-0x{to:02X}", EcClockGen::CLOCK_GEN_ADDRESS);
        let mut b = from & !0xF;
        while b <= to {
            let mut cells = Vec::new();
            for i in 0..16 {
                let r = b + i;
                cells.push(if r < from || r > to {
                    "  ".to_string()
                } else {
                    match gen_d.read_word(EcClockGen::CLOCK_GEN_ADDRESS, r as u8) {
                        Ok(Some(wv)) => format!("{:02X}", wv as u8),
                        _ => "--".into(),
                    }
                });
            }
            out!("  {b:02X}: {}", cells.join(" "));
            b += 16;
        }
        return 0;
    }

    // Prefer the controller already detected during HardwareModel::initialize() (either an
    // external EC clock generator or the Intel OC mailbox on LGA1700).
    let ctl = if let Some(existing) = hw.bclk_control() {
        existing
    } else {
        let Some(sio) = hw.super_io().filter(|s| EcClockGen::is_supported(Some(s))) else {
            out!("no BCLK controller available on this board");
            return 1;
        };
        let (Some(cpu), Some(meter)) = (hw.cpu(), hw.bclk().filter(|b| b.is_available())) else {
            out!("no BCLK meter");
            return 1;
        };
        let thread = cpu.first_p_thread();
        let fresh = Arc::new(BclkController::new(
            EcClockGen::new(EcMailbox::new(sio)),
            Box::new(move || meter.measure_bclk_from_cycles(thread, 150).ok().flatten()),
        ));
        if !fresh.capture_baseline().unwrap_or_else(|e| {
            out!("{e}");
            false
        }) {
            out!("{}", fresh.status());
            return 1;
        }
        fresh
    };
    out!("{}", ctl.status());

    if eq(a0, "--bclk-probe") {
        // Dividers spread across the range, including two that cross an integer boundary,
        // which is where the half-written-divider case shows up if the write order is wrong.
        let mut divs = vec![100.0, 99.5, 99.0, 98.98, 98.5, 98.02];
        if args.len() > 1 {
            let parsed: Option<Vec<f64>> = args[1..].iter().map(|a| parse_f64(a)).collect();
            match parsed {
                Some(p) => divs = p,
                None => {
                    out!("dividers must be numbers");
                    return 1;
                }
            }
        }
        let ok = ctl.probe_dividers(&divs, Some(&print)).unwrap_or_else(|e| { out!("{e}"); false });
        out!("{}{}", if ok { "" } else { "FAILED: " }, ctl.status());
        return if ok { 0 } else { 1 };
    }

    if eq(a0, "--bclk-cal") {
        let ok = ctl.calibrate(Some(&print)).unwrap_or_else(|e| { out!("{e}"); false });
        out!("{}{}", if ok { "calibrated: " } else { "FAILED: " }, ctl.status());
        return if ok { 0 } else { 1 };
    }

    let Some(want) = args.get(1).and_then(|s| parse_f64(s)) else {
        out!("usage: --bclk-set <MHz>");
        return 1;
    };
    // No pre-calibration: set_bclk establishes the scale from its own first read, the same
    // way the Base Clock row does, so this measures what the application actually costs.
    let set = ctl.set_bclk(want, Some(&print)).unwrap_or_else(|e| { out!("{e}"); false });
    out!("{}{}", if set { "ok: " } else { "FAILED: " }, ctl.status());
    if set { 0 } else { 1 }
}

/// Decisive A/B: does a mailbox core-voltage override move the voltage the VRM actually
/// delivers? Raises the request by 60 mV (safe: well inside the normal range), measures the
/// real rail with the Super I/O, and restores the previous setting.
fn vcore_test(report_path: &Path) -> i32 {
    let mut sb = String::new();
    macro_rules! w {
        ($($t:tt)*) => {{ let s = format!($($t)*); out!("{s}"); sb.push_str(&s); sb.push_str("\r\n"); }};
    }
    let hw = model_quiet();
    let Some(cpu) = hw.cpu() else {
        w!("This test drives the Intel OC mailbox; not available on this CPU.");
        write_file(report_path, &sb);
        return 1;
    };
    let Some(sio) = hw.super_io() else {
        w!("No Super I/O: cannot measure the real rail.");
        write_file(report_path, &sb);
        return 1;
    };
    let mb = cpu.mailbox();
    // Read before anything is written, so that whatever stops the test below, the domain goes
    // back to this: a failed measurement used to return with a test value still in place.
    let s0 = match mb.read_domain(OcMailbox::DOMAIN_CORE) {
        Ok(s) => s,
        Err(e) => {
            w!("ERROR: {e}");
            write_file(report_path, &sb);
            return 1;
        }
    };
    let load = Load::start(p_core_count(&cpu));

    let r: anyhow::Result<()> = (|| {
        let Some(vcore_idx) = sio.vcore_index() else {
            anyhow::bail!("This board has no Vcore sensor: the CPU makes its core voltage itself. Watch the VID instead.");
        };
        let measure = || -> anyhow::Result<(f64, f64)> {
            native::sleep_ms(600);
            let (mut vid_sum, mut vc_sum, mut c, mut vc_c) = (0.0, 0.0, 0, 0);
            for _ in 0..8 {
                let (_, vid) = cpu.read_perf_status(cpu.first_p_thread())?;
                vid_sum += vid;
                if let Some(v) = sio.read_voltage(vcore_idx) {
                    vc_sum += v;
                    vc_c += 1;
                }
                c += 1;
                native::sleep_ms(60);
            }
            if vc_c == 0 {
                anyhow::bail!("Super I/O Vcore channel {vcore_idx} returned no readings.");
            }
            Ok((vid_sum / c as f64, vc_sum / vc_c as f64))
        };

        let m0 = measure()?;
        w!("Baseline     : mailbox {s0}");
        w!("               VID {:.3} V, real Vcore {:.3} V", m0.0, m0.1);
        w!("");

        // A board can clamp upward while still following downward, and the adaptive-offset path
        // is a different mechanism from a static override, so test all three before concluding.
        let mut results: Vec<(String, f64, f64)> = Vec::new();
        let mut try_one = |name: &str, s: VfDomainSettings, sb: &mut String| -> anyhow::Result<()> {
            mb.write_domain(OcMailbox::DOMAIN_CORE, &s)?;
            let m = measure()?;
            let (d_vid, d_rail) = ((m.0 - m0.0) * 1000.0, (m.1 - m0.1) * 1000.0);
            let line = format!(
                "{name:<22}: VID {:.3} V ({d_vid:+.0} mV), real Vcore {:.3} V ({d_rail:+.0} mV)",
                m.0, m.1
            );
            out!("{line}");
            sb.push_str(&line);
            sb.push_str("\r\n");
            results.push((name.to_string(), d_vid, d_rail));
            mb.write_domain(OcMailbox::DOMAIN_CORE, &s0)?;
            native::sleep_ms(400);
            Ok(())
        };

        let base_target = if s0.override_mode { s0.target_volts } else { m0.0 };
        let with = |override_mode: bool, target: f64, offset: f64| VfDomainSettings {
            max_ratio: s0.max_ratio,
            override_mode,
            target_volts: target,
            offset_volts: offset,
        };
        try_one("override +60 mV", with(true, base_target + 0.060, s0.offset_volts), &mut sb)?;
        try_one("override -60 mV", with(true, base_target - 0.060, s0.offset_volts), &mut sb)?;
        try_one("offset -60 mV", with(s0.override_mode, s0.target_volts, s0.offset_volts - 0.060), &mut sb)?;
        try_one("adaptive, offset -60", with(false, 0.0, -0.060), &mut sb)?;

        mb.write_domain(OcMailbox::DOMAIN_CORE, &s0)?;
        let m2 = measure()?;
        w!("");
        w!("Restored     : mailbox {}", mb.read_domain(OcMailbox::DOMAIN_CORE)?);
        w!("               VID {:.3} V, real Vcore {:.3} V", m2.0, m2.1);
        w!("");
        // What matters is whether the rail tracked the VID, not how big the step happened to be:
        // in adaptive mode the CPU clamps the request to its V/F curve, so a 60 mV ask can
        // legitimately produce a 20 mV VID move - and the rail should move that same 20 mV.
        let followed: Vec<&(String, f64, f64)> = results
            .iter()
            .filter(|r| r.1.abs() >= 10.0 && r.2.signum() == r.1.signum() && r.2.abs() >= r.1.abs() * 0.6)
            .collect();
        if followed.is_empty() {
            w!("VERDICT: no path moved the rail. The board pins Vcore; only a VRM-side write can change it.");
        } else {
            w!(
                "VERDICT: the rail follows the CPU. Paths verified: {}.",
                followed.iter().map(|f| format!("{} (VID {:+.0} mV -> rail {:+.0} mV)", f.0, f.1, f.2)).collect::<Vec<_>>().join(", ")
            );
            w!("The Core Voltage rows control real Vcore on this board.");
        }
        Ok(())
    })();
    if let Err(e) = r {
        w!("ERROR: {e}");
    }
    if let Some(problem) = put_domain_back(mb, OcMailbox::DOMAIN_CORE, &s0) {
        w!("{problem}");
    }
    load.stop();
    write_file(report_path, &sb);
    0
}

/// Writes a mailbox domain back to what it was found at, when it is not there now. `None` when
/// nothing had to be done; otherwise what happened, for the report.
fn put_domain_back(mb: &OcMailbox, domain: i32, found: &VfDomainSettings) -> Option<String> {
    let now = mb.read_domain(domain).ok().map(|d| OcMailbox::encode(&d));
    if now == Some(OcMailbox::encode(found)) {
        return None;
    }
    Some(match mb.write_domain(domain, found) {
        Ok(()) => format!("Restored domain {domain} to {found} after the test stopped part way."),
        Err(e) => format!(
            "RESTORE FAILED: domain {domain} still differs from {found}: {e}. A reboot clears it."
        ),
    })
}

/// Read-only scan of the PCH SMBus for PMBus voltage regulators (VRM controllers).
fn smbus_scan(report_path: &Path) -> i32 {
    let sb = Arc::new(std::sync::Mutex::new(String::new()));
    let w = |s: String| {
        let mut b = native::lock(&sb);
        b.push_str(&s);
        b.push_str("\r\n");
    };
    let hw = HardwareModel::new();
    {
        let sb = sb.clone();
        hw.on_log(move |m| {
            let mut b = native::lock(&sb);
            b.push_str("  log: ");
            b.push_str(m);
            b.push_str("\r\n");
        });
    }
    hw.initialize();
    let Some(bus) = hw.smbus() else {
        w("No SMBus.".into());
        write_file(report_path, &native::lock(&sb));
        return 1;
    };
    w(format!("Scanning {}", hw.smbus_status()));
    for addr in 0x08u8..=0x77 {
        let r00 = bus.read_byte(addr, 0x00);
        let r20 = bus.read_byte(addr, 0x20);
        if r00.is_none() && r20.is_none() {
            continue;
        }
        let hex2 = |v: Option<u8>| v.map(|b| format!("{b:02X}")).unwrap_or_else(|| "--".into());
        let hex4 = |v: Option<u16>| v.map(|b| format!("{b:04X}")).unwrap_or_else(|| "--".into());
        let mut line = format!("0x{addr:02X}: r00={} VOUT_MODE(20)={}", hex2(r00), hex2(r20));
        for (reg, name) in [(0x01u8, "OPERATION"), (0x02, "ON_OFF"), (0x98, "PMBUS_REV"), (0x19, "CAPABILITY")] {
            let _ = write!(line, " {name}={}", hex2(bus.read_byte(addr, reg)));
        }
        for (reg, name) in [
            (0x21u8, "VOUT_CMD"),
            (0x22, "VOUT_TRIM"),
            (0x23, "VOUT_CAL_OFS"),
            (0x24, "VOUT_MAX"),
            (0x8B, "READ_VOUT"),
            (0x8C, "READ_IOUT"),
            (0x8D, "READ_TEMP"),
            (0x88, "READ_VIN"),
            (0x96, "READ_POUT"),
        ] {
            let _ = write!(line, " {name}={}", hex4(bus.read_word(addr, reg)));
        }
        w(line);
    }
    write_file(report_path, &native::lock(&sb));
    0
}

/// Diagnostic: does the CPU follow small changes through each write path? Every change is
/// tiny (10 mV, one ratio step down) and the exact previous values are restored afterwards.
fn voltage_test(report_path: &Path) -> i32 {
    let sb = Arc::new(std::sync::Mutex::new(String::new()));
    let w = |s: String| {
        let mut b = native::lock(&sb);
        b.push_str(&s);
        b.push_str("\r\n");
    };
    let hw = HardwareModel::new();
    {
        let sb = sb.clone();
        hw.on_log(move |m| {
            let mut b = native::lock(&sb);
            b.push_str("  log: ");
            b.push_str(m);
            b.push_str("\r\n");
        });
    }
    hw.initialize();
    let Some(cpu) = hw.cpu() else {
        w("This test drives the Intel OC mailbox; not available on this CPU.".into());
        write_file(report_path, &native::lock(&sb));
        return 1;
    };
    let drv = hw.driver().unwrap();
    let thread = cpu.first_p_thread();

    // Busy-load one P-core for a moment and read its VID / ratio and the ring ratio while loaded.
    let sample = || -> anyhow::Result<(f64, i32, i32)> {
        native::run_on_cpu(thread, || {
            let sw = Instant::now();
            let mut x = 1.0001f64;
            while sw.elapsed().as_millis() < 250 {
                x = (x * 1.000001 + 1e-9).sqrt();
            }
            let (mut vsum, mut n, mut r) = (0.0, 0, 0);
            for _ in 0..20 {
                let v = drv.read_msr(IntelCpu::MSR_IA32_PERF_STATUS, -1).unwrap_or(0);
                vsum += ((v >> 32) & 0xFFFF) as f64 / 8192.0;
                n += 1;
                r = ((v >> 8) & 0xFF) as i32;
                for _ in 0..20000 {
                    x = (x + 1e-9).sqrt();
                }
            }
            std::hint::black_box(x);
            let u = drv.read_msr(IntelCpu::MSR_UNCORE_PERF_STATUS, -1).unwrap_or(0);
            (vsum / n as f64, r, (u & 0x7F) as i32)
        })
    };

    // What the test changes, as found, so it all goes back whatever stops it part way: an error
    // from any read used to return straight past the restores below it.
    let mut found_dom0: Option<VfDomainSettings> = None;
    let mut found_dom2: Option<VfDomainSettings> = None;
    let mut found_ring: Option<(i32, i32)> = None;
    let r: anyhow::Result<()> = (|| {
        let mb = cpu.mailbox();
        let s0 = mb.read_domain(0)?;
        found_dom0 = Some(s0.clone());
        let base0 = sample()?;
        w(format!("Baseline: dom0 {s0}; loaded VID {:.3} V at x{}, ring x{}", base0.0, base0.1, base0.2));

        let vf = |max_ratio: i32, override_mode: bool, target_volts: f64, offset_volts: f64| VfDomainSettings {
            max_ratio,
            override_mode,
            target_volts,
            offset_volts,
        };

        // 1. Override target +10 mV (keep mode as the BIOS left it)
        let t = vf(s0.max_ratio, true, (if s0.override_mode { s0.target_volts } else { base0.0 }) + 0.010, s0.offset_volts);
        mb.write_domain(0, &t)?;
        native::sleep_ms(300);
        let rb = mb.read_domain(0)?;
        let a1 = sample()?;
        w(format!(
            "Override +10mV: wrote {t}; readback {rb}; loaded VID {:.3} V (delta {:+.0} mV)",
            a1.0,
            (a1.0 - base0.0) * 1000.0
        ));
        mb.write_domain(0, &s0)?;
        native::sleep_ms(200);

        // 2. Offset -10 mV in the current mode
        let o = vf(s0.max_ratio, s0.override_mode, s0.target_volts, s0.offset_volts - 0.010);
        mb.write_domain(0, &o)?;
        native::sleep_ms(300);
        let rb = mb.read_domain(0)?;
        let a2 = sample()?;
        w(format!(
            "Offset -10mV: wrote {o}; readback {rb}; loaded VID {:.3} V (delta {:+.0} mV)",
            a2.0,
            (a2.0 - base0.0) * 1000.0
        ));
        mb.write_domain(0, &s0)?;
        native::sleep_ms(200);

        // 3. Adaptive offset -10 mV (mode bit cleared)
        let ad = vf(s0.max_ratio, false, 0.0, -0.010);
        mb.write_domain(0, &ad)?;
        native::sleep_ms(300);
        let rb = mb.read_domain(0)?;
        let a3 = sample()?;
        w(format!(
            "Adaptive offset -10mV: wrote {ad}; readback {rb}; loaded VID {:.3} V (delta {:+.0} mV)",
            a3.0,
            (a3.0 - base0.0) * 1000.0
        ));
        mb.write_domain(0, &s0)?;
        native::sleep_ms(200);
        w(format!("Restored dom0: {}; loaded VID {:.3} V", mb.read_domain(0)?, sample()?.0));

        // 4. Ring: MSR 0x620 max ratio -1
        let (rmax, rmin) = cpu.read_ring_ratio()?;
        found_ring = Some((rmax, rmin));
        let d2 = mb.read_domain(2)?;
        found_dom2 = Some(d2.clone());
        w(format!("Ring baseline: 0x620 max {rmax} min {rmin}; mailbox dom2 {d2}; loaded ring x{}", base0.2));
        cpu.write_ring_ratio(rmax - 1, None)?;
        native::sleep_ms(300);
        let (rmax2, rmin2) = cpu.read_ring_ratio()?;
        let r1 = sample()?;
        w(format!("0x620 max={}: readback max {rmax2} min {rmin2}; loaded ring x{}", rmax - 1, r1.2));
        cpu.write_ring_ratio(rmax, Some(rmin))?;
        native::sleep_ms(200);

        // 5. Ring: mailbox domain 2 ratio -1. A domain that reports no ratio (0) has none to step
        // down from: 0 - 1 went out as 0xFF, a x255 ring request.
        if d2.max_ratio <= 4 {
            w(format!(
                "mailbox dom2 reports ratio {}: no step down to test, skipped",
                d2.max_ratio
            ));
        } else {
            let d2n = vf(
                d2.max_ratio - 1,
                d2.override_mode,
                d2.target_volts,
                d2.offset_volts,
            );
            mb.write_domain(2, &d2n)?;
            native::sleep_ms(300);
            let d2rb = mb.read_domain(2)?;
            let r2 = sample()?;
            let ring_now = cpu.read_ring_ratio()?;
            w(format!(
                "mailbox dom2 ratio={}: readback {d2rb}; 0x620 now ({}, {}); loaded ring x{}",
                d2.max_ratio - 1,
                ring_now.0,
                ring_now.1,
                r2.2
            ));
        }
        mb.write_domain(2, &d2)?;
        cpu.write_ring_ratio(rmax, Some(rmin))?;
        native::sleep_ms(200);
        let ring_now = cpu.read_ring_ratio()?;
        w(format!(
            "Restored ring: 0x620 ({}, {}); dom2 {}; loaded ring x{}",
            ring_now.0,
            ring_now.1,
            mb.read_domain(2)?,
            sample()?.2
        ));

        // 6. Core ratio: 0x1AD vs mailbox dom0 ratio
        let d0 = mb.read_domain(0)?;
        w(format!(
            "Core ratio: 0x1AD all-core {}, mailbox dom0 max ratio {}, loaded x{}",
            cpu.read_p_core_all_core_ratio()?,
            d0.max_ratio,
            base0.1
        ));

        // 7. Does the VRM follow the VID? Package power under an all-core load scales with V^2.
        let power_under_load = |seconds: u64| -> anyhow::Result<f64> {
            let load = Load::start(p_core_count(&cpu));
            native::sleep_ms(700); // settle
            let (e0, wrap) = cpu.read_package_energy()?;
            let sw = Instant::now();
            native::sleep_ms(seconds * 1000);
            let (e1, _) = cpu.read_package_energy()?;
            load.stop();
            Ok(energy_delta(e0, e1, wrap) / sw.elapsed().as_secs_f64())
        };
        let _ = power_under_load(1)?; // warm-up, discarded
        // Interleaved A/B with the load running continuously: removes the drift seen in single phases.
        {
            let load = Load::start(p_core_count(&cpu));
            native::sleep_ms(1500);
            let up = vf(s0.max_ratio, true, (if s0.override_mode { s0.target_volts } else { base0.0 }) + 0.040, s0.offset_volts);
            let phase = |s: &VfDomainSettings| -> anyhow::Result<f64> {
                mb.write_domain(0, s)?;
                native::sleep_ms(300);
                let (e0, wrap) = cpu.read_package_energy()?;
                let sw = Instant::now();
                native::sleep_ms(1200);
                let (e1, _) = cpu.read_package_energy()?;
                Ok(energy_delta(e0, e1, wrap) / sw.elapsed().as_secs_f64())
            };
            let (mut base_p, mut up_p) = (Vec::new(), Vec::new());
            let phases: anyhow::Result<()> = (|| {
                for _ in 0..4 {
                    base_p.push(phase(&s0)?);
                    up_p.push(phase(&up)?);
                }
                Ok(())
            })();
            let restore = mb.write_domain(0, &s0);
            load.stop();
            phases?;
            restore?;
            let mut vid_up = 0.0;
            let _ = (|| -> anyhow::Result<()> {
                mb.write_domain(0, &up)?;
                native::sleep_ms(200);
                vid_up = sample()?.0;
                mb.write_domain(0, &s0)
            })();
            let avg = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
            let (mb0, mb1) = (avg(&base_p), avg(&up_p));
            let join = |v: &[f64]| v.iter().map(|p| format!("{p:.1}")).collect::<Vec<_>>().join("/");
            w(format!(
                "VRM check (4 interleaved rounds, all-core load): base {} W avg {mb0:.1}; +40 mV {} W avg {mb1:.1}; ratio {:.3}, expected ~{:.3} if the VRM follows VID ({:.3} -> {vid_up:.3})",
                join(&base_p),
                join(&up_p),
                mb1 / mb0,
                (vid_up / base0.0).powi(2),
                base0.0
            ));
        }
        w(format!("Restored dom0: {}", mb.read_domain(0)?));
        Ok(())
    })();
    if let Err(e) = r {
        w(format!("ERROR: {e:?}"));
    }
    let mb = cpu.mailbox();
    for (domain, found) in [(0, &found_dom0), (2, &found_dom2)] {
        if let Some(problem) = found.as_ref().and_then(|f| put_domain_back(mb, domain, f)) {
            w(problem);
        }
    }
    if let Some((rmax, rmin)) = found_ring
        && cpu.read_ring_ratio().ok() != Some((rmax, rmin))
    {
        match cpu.write_ring_ratio(rmax, Some(rmin)) {
            Ok(()) => w(format!(
                "Restored ring ratio to ({rmax}, {rmin}) after the test stopped part way."
            )),
            Err(e) => w(format!(
                "RESTORE FAILED: ring ratio still differs from ({rmax}, {rmin}): {e}. A reboot clears it."
            )),
        }
    }
    write_file(report_path, &native::lock(&sb));
    0
}

/// Raw SMU mailbox transaction for research: --smu rsmu|mp1|hsmp 0xMSG [arg0 arg1 ...].
/// Prints the status and the six argument registers after the call. Anything sent here goes
/// straight to the firmware; know what the message does before using it.
fn smu_command(a: &[String]) -> i32 {
    let hw = model_quiet();
    let Some(amd) = hw.amd().filter(|_| hw.smu_available()) else {
        out!("No AMD SMU.");
        return 1;
    };
    let smu = amd.smu();
    let msgs = smu.messages();
    let mb = match a[0].to_lowercase().as_str() {
        "rsmu" => Some(msgs.rsmu),
        "mp1" => Some(msgs.mp1),
        "hsmp" => Some(msgs.hsmp),
        _ => None,
    };
    let Some(mb) = mb else {
        out!("mailbox must be rsmu, mp1 or hsmp");
        return 1;
    };
    let Some(msg) = parse_u32(&a[1]) else {
        out!("'{}' is not a number", a[1]);
        return 1;
    };
    let mut margs = [0u32; 6];
    for i in 2..a.len().min(8) {
        match parse_u32(&a[i]) {
            Some(v) => margs[i - 2] = v,
            None => {
                out!("'{}' is not a number", a[i]);
                return 1;
            }
        }
    }
    let st = smu.send(&mb, msg, &mut margs);
    let line = format!(
        "{} (msg 0x{:08X}) message 0x{msg:X}: {} (0x{:02X}); args = {}",
        mb.name,
        mb.msg,
        AmdSmu::describe(st),
        st.code(),
        margs.iter().map(|x| format!("0x{x:08X}")).collect::<Vec<_>>().join(" ")
    );
    out!("{line}");
    append_file(
        &report_dir().join("smu.txt"),
        &format!("[{}] {line}\r\n", chrono::Local::now().format("%H:%M:%S")),
    );
    if st == SmuStatus::Ok { 0 } else { 2 }
}

/// Reads a run of SMN registers: --smn 0x73000 [count]. Prints hex and the SVI3 / SVI2 VID decodes, to smn.txt as well.
fn smn_dump(start: &str, count: i32) -> i32 {
    let mut sb = String::new();
    let hw = model_quiet();
    let Some(amd) = hw.amd() else {
        out!("No AMD CPU.");
        return 1;
    };
    let Some(a0) = parse_u32(start) else {
        out!("'{start}' is not a number");
        return 1;
    };
    for i in 0..count.max(0) as u32 {
        let Some(a) = i.checked_mul(4).and_then(|off| a0.checked_add(off)) else {
            break;
        };
        let line = match amd.smu().read_smn(a) {
            Some(v) => {
                let (svi3, svi2) = ((v >> 6) & 0x1FF, v >> 24);
                let hi = (v >> 16) & 0x1FF;
                format!(
                    "0x{a:08X} = 0x{v:08X}  svi3[14:6]={svi3} -> {:.3} V  svi3[24:16]={hi} -> {:.3} V  svi2[31:24]={svi2} -> {:.3} V  low16={}",
                    0.245 + svi3 as f64 * 0.005,
                    0.245 + hi as f64 * 0.005,
                    1.55 - svi2 as f64 * 0.00625,
                    v & 0xFFFF
                )
            }
            None => format!("0x{a:08X} = read failed"),
        };
        out!("{line}");
        sb.push_str(&line);
        sb.push_str("\r\n");
    }
    append_file(&report_dir().join("smn.txt"), &sb);
    0
}

/// Applies rows by id through the same path the window uses: `--apply ppt 150`. Logs to the
/// console and apply.txt.
/// `--apply row value [row value ...]`: the pairs run in order in one process, so `0` (restore the
/// value captured at start-up) refers to the state before the first pair. Stops at the first
/// failure and returns its code.
fn apply_settings(pairs: &[String]) -> i32 {
    if pairs.len() % 2 != 0 {
        out!("usage: --apply <row> <value> [<row> <value> ...]");
        return 1;
    }
    let hw = HardwareModel::new();
    let sb = Arc::new(std::sync::Mutex::new(String::new()));
    let w = {
        let sb = sb.clone();
        move |m: &str| {
            out!("{m}");
            let mut b = native::lock(&sb);
            b.push_str(m);
            b.push_str("\r\n");
        }
    };
    {
        let w = w.clone();
        hw.on_log(move |m| w(&format!("  log: {m}")));
    }
    hw.initialize();
    // Every pair is read before the first is written: a typing mistake in the last one must not leave
    // the others applied.
    let rc = match read_pairs(&hw, pairs) {
        Ok(work) => work.iter().map(|(id, value)| apply_one(&hw, &w, id, *value)).find(|&rc| rc != 0).unwrap_or(0),
        Err(reason) => {
            w(&reason);
            1
        }
    };
    append_file(&report_dir().join("apply.txt"), &native::lock(&sb));
    rc
}

fn read_pairs(hw: &HardwareModel, pairs: &[String]) -> Result<Vec<(String, f64)>, String> {
    pairs
        .chunks(2)
        .map(|pair| {
            let (id, text) = (&pair[0], &pair[1]);
            let row = hw.setting(id).ok_or_else(|| {
                let ids: Vec<String> = hw.settings().iter().map(|s| s.id.clone()).collect();
                format!("no row '{id}'. Rows: {}", ids.join(", "))
            })?;
            let value = row.try_parse(text).ok_or_else(|| format!("'{text}' is not a number"))?;
            Ok((row.id, value))
        })
        .collect()
}

fn apply_one(hw: &HardwareModel, w: &dyn Fn(&str), id: &str, value: f64) -> i32 {
    let Some(s) = hw.setting(id) else { return 1 };
    w(format!("{}: before = {} {}", s.name, s.current_text(), s.unit).trim_end());
    let ok = hw.apply(id, value);
    let after = hw.setting(id).unwrap_or(s);
    let result = if ok { "OK" } else { "FAILED" };
    w(format!("{}: apply {result}, now = {} {}", after.name, after.current_text(), after.unit).trim_end());
    if ok { 0 } else { 2 }
}

/// Dumps the whole SMU power table as index / offset / float, for layout research on a new firmware.
fn pm_dump(report_path: &Path) -> i32 {
    let sb = Arc::new(std::sync::Mutex::new(String::new()));
    let hw = HardwareModel::new();
    {
        let sb = sb.clone();
        hw.on_log(move |m| {
            let mut b = native::lock(&sb);
            b.push_str("  log: ");
            b.push_str(m);
            b.push_str("\r\n");
        });
    }
    hw.initialize();
    let mut out = native::lock(&sb).clone();
    let Some(amd) = hw.amd().filter(|_| hw.smu_available()) else {
        out.push_str("No AMD SMU.\r\n");
        write_file(report_path, &out);
        return 1;
    };
    let smu = amd.smu();
    let _ = write!(
        out,
        "{} - {}; SMU {}; table v0x{:08X} at 0x{:X} size 0x{:X}\r\n",
        amd.brand_string(),
        amd.code_name(),
        smu.version_text(),
        smu.table_version(),
        smu.table_address(),
        smu.table_size()
    );
    let table = if smu.refresh_table() { smu.table() } else { None };
    let Some(t) = table else {
        let _ = write!(out, "table read failed: {}\r\n", smu.last_table_error().unwrap_or_default());
        write_file(report_path, &out);
        return 1;
    };
    out.push_str("index  offset  value\r\n");
    for (i, v) in t.iter().enumerate() {
        let _ = write!(out, "{i:>5}  0x{:04X}  {}\r\n", i * 4, trim_4(*v as f64));
    }
    write_file(report_path, &out);
    out!("wrote {} floats to {}", t.len(), report_path.display());
    0
}

/// .NET "0.####".
fn trim_4(v: f64) -> String {
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_string() }
}

/// .NET "0.##".
fn trim_2(v: Option<f32>) -> String {
    match v {
        None => String::new(),
        Some(v) => {
            let s = format!("{v:.2}");
            let s = s.trim_end_matches('0').trim_end_matches('.');
            if s == "-0" { "0".into() } else { s.to_string() }
        }
    }
}

/// .NET "0.###" right-aligned in 10 columns.
fn trim_3_10(v: f32) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{:>10}", if s == "-0" { "0" } else { s })
}

/// Raw OC mailbox and ratio-MSR readings for mapping a new CPU generation: every domain's VF
/// word and IccMax, the per-core ratio ceiling on every logical CPU, and the turbo, ring and power
/// MSRs. Only read commands (0x10, 0x16, 0x18, 0x1C) are sent; nothing is changed.
fn mailbox_scan(report_path: &Path) -> i32 {
    let mut text = String::new();
    let mut w = |s: String| {
        out!("{s}");
        text.push_str(&s);
        text.push('\n');
    };
    let driver = match crate::hw::open_driver() {
        Ok(d) => d,
        Err(e) => {
            out!("Driver: {e}");
            return 1;
        }
    };
    let cpu = match IntelCpu::new(driver.clone()) {
        Ok(c) => c,
        Err(e) => {
            out!("CPU: {e}");
            return 1;
        }
    };
    w(format!("Roch CPU {} mailbox scan {}", crate::APP_VERSION, chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
    w(format!("Driver   : {}", crate::hw::driver_status(driver.as_ref())));
    w(format!(
        "CPU      : {} family {:X}h model 0x{:02X} stepping {} - {} ({}), microcode 0x{:X}",
        cpu.brand_string(),
        cpu.family(),
        cpu.model(),
        cpu.stepping(),
        cpu.generation(),
        cpu.platform().socket(),
        cpu.microcode_revision()
    ));
    let sm = crate::hw::smbios::SmbiosInfo::read();
    w(format!("Board    : {} / BIOS {} {}", sm.mainboard_model(), sm.bios_version, sm.bios_date));
    w(format!("Topology : {}P + {}E, {} logical", cpu.p_core_count(), cpu.e_core_count(), cpu.logical_cpus().len()));
    for c in cpu.logical_cpus() {
        w(format!("  cpu {:>2}: apic 0x{:02X} core {:>3} {}", c.index, c.apic_id, c.core_id, if c.is_p_core { "P" } else { "E" }));
    }
    w(format!("E clusters: {:?}", cpu.e_core_clusters()));
    let p = cpu.first_p_thread();
    let msr = |index: u32, on: i32| driver.read_msr(index, on).map_or_else(|| "--".to_string(), |v| format!("0x{v:016X}"));
    w(String::new());
    w(format!("Package MSRs (read on cpu {p}):"));
    for (index, name) in [
        (0xCEu32, "PLATFORM_INFO"),
        (0x194, "FLEX_RATIO"),
        (0x1A2, "TEMPERATURE_TARGET"),
        (0x1AD, "TURBO_RATIO_LIMIT"),
        (0x1AE, "TURBO_RATIO_LIMIT_CORES"),
        (0x606, "RAPL_POWER_UNIT"),
        (0x610, "PKG_POWER_LIMIT"),
        (0x614, "PKG_POWER_INFO"),
        (0x620, "UNCORE_RATIO_LIMIT"),
        (0x621, "UNCORE_PERF_STATUS"),
        (0x650, "ATOM_TURBO_RATIO_LIMIT"),
        (0x651, "ATOM_TURBO_RATIO_LIMIT_CORES"),
        (0x601, "VR_CURRENT_CONFIG"),
        (0x64F, "CORE_PERF_LIMIT_REASONS"),
    ] {
        w(format!("  0x{index:03X} {name:<30} {}", msr(index, p)));
    }
    w(String::new());
    w("Per logical CPU: PERF_STATUS, TURBO_RATIO_LIMIT, ATOM_TURBO_RATIO_LIMIT, HWP_CAPABILITIES, mailbox 0x1C ceiling".into());
    for c in cpu.logical_cpus() {
        let mb = OcMailbox::new(driver.clone(), c.index);
        let ceiling = match mb.execute(OcMailbox::CMD_READ_CORE_RATIO_CEILING, 0, 0, 0) {
            Ok((st, d)) => format!("st {st} data 0x{d:08X}"),
            Err(e) => e.to_string(),
        };
        w(format!(
            "  cpu {:>2} {}: {}  {}  {}  {}  {}",
            c.index,
            if c.is_p_core { "P" } else { "E" },
            msr(0x198, c.index),
            msr(0x1AD, c.index),
            msr(0x650, c.index),
            msr(0x771, c.index),
            ceiling
        ));
    }
    w(String::new());
    w(format!("OC mailbox on cpu {p} (status: 0 ok, 1 invalid command, 7 invalid domain):"));
    let mb = cpu.mailbox();
    for domain in 0u8..16 {
        let vf = mb.execute(OcMailbox::CMD_READ_VF, domain, 0, 0);
        let icc = mb.execute(OcMailbox::CMD_READ_ICCMAX, domain, 0, 0);
        let fmt = |r: &anyhow::Result<(u8, u32)>| match r {
            Ok((st, d)) => format!("st {st} 0x{d:08X}"),
            Err(e) => e.to_string(),
        };
        let decoded = match vf {
            Ok((0, d)) => format!("  = {}", OcMailbox::decode(d)),
            _ => String::new(),
        };
        w(format!("  domain {domain:>2}: VF {}  IccMax {}{decoded}", fmt(&vf), fmt(&icc)));
    }
    match mb.execute(OcMailbox::CMD_READ_MISC_TURBO, 0, 0, 0) {
        Ok((st, d)) => w(format!("  misc turbo (0x18): st {st} 0x{d:08X}")),
        Err(e) => w(format!("  misc turbo (0x18): {e}")),
    }
    #[cfg(target_os = "linux")]
    {
        w(String::new());
        w("Kernel view (cpufreq max kHz per CPU, uncore limits):".into());
        let read = |p: String| std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_else(|_| "--".into());
        let maxes: Vec<String> = cpu
            .logical_cpus()
            .iter()
            .map(|c| read(format!("/sys/devices/system/cpu/cpu{}/cpufreq/cpuinfo_max_freq", c.index)))
            .collect();
        w(format!("  cpuinfo_max_freq: {}", maxes.join(" ")));
        let u = "/sys/devices/system/cpu/intel_uncore_frequency/package_00_die_00";
        w(format!("  uncore: min {} max {} initial max {}", read(format!("{u}/min_freq_khz")), read(format!("{u}/max_freq_khz")), read(format!("{u}/initial_max_freq_khz"))));
    }
    write_file(report_path, &text);
    0
}

/// Raw answers of the core voltage domain to a no-change write and to a -5 mV offset, each read
/// back and the original put back. For telling "locked" from "nothing to change" on a new CPU.
fn core_offset_probe() -> i32 {
    let driver = match crate::hw::open_driver() {
        Ok(d) => d,
        Err(e) => {
            out!("Driver: {e}");
            return 1;
        }
    };
    let cpu = match IntelCpu::new(driver) {
        Ok(c) => c,
        Err(e) => {
            out!("CPU: {e}");
            return 1;
        }
    };
    let mb = cpu.mailbox();
    let read = || mb.execute(OcMailbox::CMD_READ_VF, 0, 0, 0);
    let Ok((0, original)) = read() else {
        out!("domain 0 unreadable: {:?}", read());
        return 1;
    };
    out!("domain 0 now 0x{original:08X} = {}", OcMailbox::decode(original));
    let mut tries = vec![("no-change write", original)];
    let mut offset = OcMailbox::decode(original);
    offset.offset_volts = -0.005;
    offset.override_mode = false;
    offset.target_volts = 0.0;
    tries.push(("-5 mV offset", OcMailbox::encode(&offset)));
    for (label, word) in tries {
        let answer = mb.execute(OcMailbox::CMD_WRITE_VF, 0, 0, word);
        let after = read();
        out!("{label}: wrote 0x{word:08X}, status {:?}, reads {:?}", answer.as_ref().map(|a| a.0), after.as_ref().map(|a| format!("0x{:08X}", a.1)));
        if let Ok((_, now)) = after {
            if now != original {
                // The CPU answers 0x08 (busy) while it applies the change just made, so the
                // put-back is retried until the domain reads as it did.
                let mut restored = false;
                for attempt in 0..20 {
                    if attempt > 0 {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                    let back = mb.execute(OcMailbox::CMD_WRITE_VF, 0, 0, original);
                    let reads = read();
                    out!("  restore: status {:?}, reads {:?}", back.map(|a| a.0), reads.as_ref().map(|a| format!("0x{:08X}", a.1)));
                    if matches!(reads, Ok((_, value)) if value == original) {
                        restored = true;
                        break;
                    }
                }
                if !restored {
                    out!("  NOT RESTORED: domain 0 should read 0x{original:08X}. Set the core offset back in Roch CPU or reboot.");
                    return 1;
                }
            }
        }
    }
    0
}

/// Whether this CPU takes a per-core ratio limit (mailbox 0x1D): the last core's raw answers to a
/// no-change write and to four bins down, the ratio it then runs at under load, and the limit put
/// back. Only ever lowers a ratio.
fn core_ceiling_probe() -> i32 {
    let driver = match crate::hw::open_driver() {
        Ok(d) => d,
        Err(e) => {
            out!("Driver: {e}");
            return 1;
        }
    };
    let cpu = match IntelCpu::new(driver.clone()) {
        Ok(c) => c,
        Err(e) => {
            out!("CPU: {e}");
            return 1;
        }
    };
    let Some(&thread) = cpu.p_core_threads().last() else {
        out!("no P-core found");
        return 1;
    };
    let mb = OcMailbox::new(driver, thread);
    let read = || mb.execute(OcMailbox::CMD_READ_CORE_RATIO_CEILING, 0, 0, 0);
    let write = |ratio: u32| mb.execute(OcMailbox::CMD_WRITE_CORE_RATIO_CEILING, 0, 0, ratio);
    let show = |r: &anyhow::Result<(u8, u32)>| match r {
        Ok((st, d)) => format!("status 0x{st:02X} data 0x{d:08X}"),
        Err(e) => e.to_string(),
    };
    let Ok((0, original)) = read() else {
        out!("CPU {thread}: limit unreadable: {}", show(&read()));
        return 1;
    };
    let ratio = original & 0xFF;
    if ratio == 0 {
        out!("CPU {thread}: reports no limit of its own; nothing was written.");
        return 1;
    }
    let loaded = || crate::write_test::loaded_ratio(&cpu, thread);
    out!("CPU {thread}: limit x{ratio} (0x{original:08X}), runs x{} under load", loaded());
    for (label, wanted) in [("no-change write", ratio), ("four bins down", ratio.saturating_sub(4).max(8))] {
        out!("{label}: x{wanted}: {}", show(&write(wanted)));
        std::thread::sleep(std::time::Duration::from_millis(300));
        out!("  reads {}, runs x{} under load", show(&read()), loaded());
    }
    let mut back = read();
    for _ in 0..20 {
        if matches!(back, Ok((0, d)) if d & 0xFF == ratio) {
            break;
        }
        out!("restore x{ratio}: {}", show(&write(ratio)));
        std::thread::sleep(std::time::Duration::from_millis(200));
        back = read();
    }
    let ok = matches!(back, Ok((0, d)) if d == original);
    out!("now {}, runs x{} under load: {}", show(&back), loaded(), if ok { "back as found" } else { "NOT as found; reboot to restore it" });
    if ok { 0 } else { 1 }
}

/// Lists the switches.
fn help() -> i32 {
    out!(
        "Roch CPU {} - CPU and memory tuning for Intel LGA1700, LGA1851 and LGA2066 and AMD Ryzen.
Run with no arguments for the window. Everything below needs administrator rights
(on Linux: run it with sudo). Reports are written beside the program on Windows and to
the current directory on Linux.

Reporting
  --probe [file]        hardware readings and current settings; no tuning writes.
                        Attach this when reporting a board that misbehaves.
  --intel-audit [file]  per-thread Intel register and mailbox readings.
  --core-offset-probe   the core domain's raw answers to a no-change write and to -5 mV,
                        each read back and put back. For telling a lock from a busy CPU.
  --core-ceiling-probe  whether the CPU takes a per-core ratio limit: one core lowered four bins,
                        its clock checked under load, then put back.
  --mailbox-scan [file] every OC mailbox domain and the ratio MSRs on every core, raw;
                        read commands only. For mapping a CPU generation this has not seen.
  --asus-audit         ASUS control metadata and measured clocks; no tuning writes.
  --windows-audit      read this boot's restricted-MSR events; no hardware access.
  --ring-validate      briefly lower the ring ceiling, check live clock, restore.
  --ecore-validate N   test E-core ratio (up to 44 and one step above current), restore.
  --intel-validate V   temporary lower P-core ceiling and voltage-target check;
                       closes no apps, requires one instance, restores snapshots.
  --help                this list.
  --version             the version, and nothing else.

Linux: stop asking for the password at each launch
  setup                 install a root-owned copy and a polkit rule (run with sudo).
  setup --status | --show | --undo

Tuning without the window
  --apply <row> <value> [<row> <value> ...]
                        apply rows through the same path the window uses, in order,
                        in one process (0 restores the value found at start-up, except
                        where 0 is a value of its own: an offset, a Curve Optimizer count.
                        A Ryzen's PPT, TDC and EDC go to the CPU's stock limits).

Checking a control that seems to do nothing
  --write-test [file]   write every Intel row a small step, measure the effect (clocks under
                        load, the kernel's RAPL view, the board and PMIC sensors), then put
                        every register back exactly as found and prove it. Close the window first.
  --asus-voltage-validate  test ASUS Manual SVID at 1.275/1.300 V, then restore.
  --asus-bclk-validate     test nominal 101 MHz in measured steps, then restore.
  --asus-rail-validate sa|l2 volts  test the selected ASUS voltage and sensor response, then restore.
  --asus-ring-voltage-validate    test Cache SVID at 1.300 V, verify CPU target, then restore.
  --vtest [file]        nudge core voltage and ring ratio, confirm the CPU follows, restore.
  --vcore-test [file]   raise the core voltage request, measure the rail the VRM produces,
                        and say plainly whether the board follows the CPU.
  --bclk-test           the three ways of measuring base clock side by side. Only the
                        core-cycle one sees a change; the other two are blind by design.
                        On AMD, the one that works there.

Base clock (Intel, MSI EC boards)
  --clkgen              read the clock generator's divider and the clock it produces.
  --clkgen-dump [a] [b] its whole register map, read-only.
  --bclk-cal            measure the oscillator, confirm the divider model, restore.
  --bclk-probe [d...]   write a series of dividers, measure each, restore.
  --bclk-set <MHz>      set the base clock, measuring every step.

CPU VDD2 (Intel, MSI EC boards)
  --vdd2                report the regulator's code and the measured rail.
  --vdd2 <volts>        set it, one code step at a time, measuring the rail after each.

  --vr-page1           the MSI core regulator's PAGE 1 output (switches PAGE and back).

Buses and sensors
  --sio-dump            every Super I/O voltage channel.
  --sio-ldn             the Super I/O's logical devices and their I/O windows.
  --smbus-scan          devices answering on the SMBus.
  --smb-regs [file]     256 registers of each known SMBus device, as binary.
  --smbus-reset         recover an SMBus wedged by another tool (Intel PCH only).

AMD
  --smu <rsmu|mp1|hsmp> <0xMSG> [args]   send one raw mailbox message. Research only:
                        it goes straight to the firmware with no checking.
  --pm-dump [file]      the SMU power table (needs PawnIO on Windows, and on Linux
                        what docs/linux.md says about it).
  --smn <0xADDR> [n]    read SMN registers.",
        crate::APP_VERSION
    );
    0
}

fn opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map(|x| x.to_string()).unwrap_or_default()
}

fn opt_fmt(v: Option<f64>, decimals: usize) -> String {
    v.map(|x| format!("{x:.decimals$}")).unwrap_or_default()
}

/// Hardware readings and current settings; no tuning writes.
fn probe(report_path: &Path) -> i32 {
    let sb = Arc::new(std::sync::Mutex::new(String::new()));
    let w = {
        let sb = sb.clone();
        move |s: &str| {
            let mut b = native::lock(&sb);
            b.push_str(s);
            b.push_str("\r\n");
        }
    };
    let hw = HardwareModel::new();
    {
        let w = w.clone();
        hw.on_log(move |m| w(&format!("  log: {m}")));
    }
    w(&format!("Roch CPU probe {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| probe_body(&hw, &w)));
    match r {
        Ok(Err(e)) => w(&format!("FATAL: {e:?}")),
        Err(_) => w("FATAL: panic while probing"),
        Ok(Ok(())) => {}
    }
    write_file(report_path, &native::lock(&sb));
    0
}

fn probe_body(hw: &HardwareModel, w: &dyn Fn(&str)) -> anyhow::Result<()> {
    hw.initialize();
    w("");
    w(&format!("Driver       : {}", hw.driver_status()));
    let sm = hw.smbios();
    w(&format!("Board        : {} / BIOS {} {}", sm.mainboard_model(), sm.bios_version, sm.bios_date));
    if let Some(cpu) = hw.cpu() {
        w(&format!(
            "CPU          : {} model 0x{:X} stepping {} ({})",
            cpu.brand_string(),
            cpu.model(),
            cpu.stepping(),
            cpu.generation()
        ));
        w(&format!(
            "Topology     : {}P + {}E, {} threads, hybrid flag={}",
            cpu.p_core_count(),
            cpu.e_core_count(),
            cpu.logical_cpus().len(),
            tf(cpu.is_hybrid())
        ));
        w(&format!(
            "PlatformInfo : base ratio {}, min ratio {}, ratio programmable={}, TDP programmable={}, TjMax {}",
            cpu.base_ratio(),
            cpu.min_ratio(),
            tf(cpu.ratio_limits_programmable()),
            tf(cpu.tdp_programmable()),
            cpu.tj_max()
        ));
        w(&format!(
            "OC lock      : {}   mailbox available: {}   PL locked: {}",
            tf(hw.oc_locked()),
            tf(hw.mailbox_available()),
            tf(hw.power_limits_locked())
        ));
        let (pr, pc) = cpu.read_p_core_turbo_table()?;
        w(&format!(
            "P turbo table: {}",
            pr.iter().enumerate().map(|(i, r)| format!("{}c={r}", pc[i])).collect::<Vec<_>>().join(" ")
        ));
        if cpu.e_core_count() > 0 {
            let (er, ec) = cpu.read_e_core_turbo_table()?;
            w(&format!(
                "E turbo table: {}",
                er.iter().enumerate().map(|(i, r)| format!("{}c={r}", ec[i])).collect::<Vec<_>>().join(" ")
            ));
        }
        let clusters = cpu.e_core_clusters();
        if !clusters.is_empty() {
            w(&format!(
                "E clusters  : {}   ratio limits {}",
                clusters.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>().join(" "),
                cpu.read_e_cluster_ratio_ceilings().iter().map(|r| r.map_or("?".into(), |v| v.to_string())).collect::<Vec<_>>().join(" ")
            ));
        }
        w(&format!(
            "P-core limits: {}",
            cpu.read_p_core_ratio_ceilings().iter().map(|r| r.map_or("?".into(), |v| v.to_string())).collect::<Vec<_>>().join(" ")
        ));
        let ring = cpu.read_ring_ratio()?;
        w(&format!("Ring         : max {} min {} current {}", ring.0, ring.1, cpu.read_current_ring_ratio()));
        let pl = cpu.read_package_power_limits()?;
        w(&format!(
            "Power limits : PL1 {} W over {} s (en={}) PL2 {} W (en={}) locked={}",
            pl.pl1,
            pl.pl1_seconds,
            tf(pl.pl1_enabled),
            pl.pl2,
            tf(pl.pl2_enabled),
            tf(pl.locked)
        ));
        if hw.mailbox_available() {
            // Domain 5 is the E-core L2 rail and domain 3 the uncore, established by
            // matching every domain against the vendor tool's displayed values; published
            // tables commonly put E-core L2 at 3, which reads a rail nobody set.
            for (id, name) in [(0, "core"), (1, "gt"), (2, "ring"), (3, "uncore"), (4, "sa"), (5, "ecore-l2")] {
                match cpu.mailbox().read_domain(id) {
                    Ok(d) => w(&format!(
                        "Mailbox dom {id} ({name}): {d}  IccMax={} A",
                        cpu.mailbox().read_icc_max(id).map(|v| v.to_string()).unwrap_or_else(|| "n/a".into())
                    )),
                    Err(e) => w(&format!("Mailbox dom {id} ({name}): {e}")),
                }
            }
        }
        w(&format!(
            "BCLK         : {} MHz ({})",
            hw.measure_bclk().map(|v| format!("{v:.3}")).unwrap_or_else(|| "n/a".into()),
            hw.bclk().map(|b| b.status().to_string()).unwrap_or_default()
        ));
        let _ = hw.read_live();
        native::sleep_ms(500);
        let live = hw.read_live();
        w(&format!(
            "Live         : {} C, x{} = {} MHz, VID {} V, ring x{}, {} W",
            opt(live.package_temp_c),
            opt(live.core_ratio),
            opt_fmt(live.core_mhz, 1),
            opt_fmt(live.core_vid, 3),
            opt(live.ring_ratio),
            opt_fmt(live.package_watts, 1)
        ));

        w("Readback alone does not establish that a setting reached the hardware. Use controlled validation for that.");
    }
    if let Some(amd) = hw.amd() {
        let smu = amd.smu();
        w(&format!(
            "CPU          : {} family {:X}h model {:02X}h stepping {} package type {} - {}, {}",
            amd.brand_string(),
            amd.family(),
            amd.model(),
            amd.stepping(),
            amd.package_type(),
            amd.code_name(),
            amd.generation()
        ));
        w(&format!(
            "Topology     : {} cores / {} threads, {} threads per core, {} CCD(s); {}",
            amd.core_count(),
            amd.logical_count(),
            amd.threads_per_core(),
            amd.ccd_count(),
            amd.topology_note()
        ));
        w(&format!(
            "Cores        : {}",
            amd.cores()
                .iter()
                .map(|c| format!(
                    "{}={} thr[{}] mask 0x{:08X}",
                    c.label(),
                    c.location(),
                    c.threads.iter().map(|t| t.to_string()).collect::<Vec<_>>().join(","),
                    smu.core_mask(c.ccd, c.core_in_ccd)
                ))
                .collect::<Vec<_>>()
                .join("  ")
        ));
        w(&format!("P0 ratio     : {}   microcode 0x{:08X}", amd.base_ratio(), amd.patch_level()));
        w(&format!(
            "SMU          : {}   OC caps {}",
            hw.smu_status(),
            hw.oc_capabilities().map(|c| format!("0x{c:X}")).unwrap_or_else(|| "n/a".into())
        ));
        if hw.smu_available() {
            let (fp, ft, fe) = smu.read_stock_limits();
            let n0 = |v: Option<f64>| v.map(|x| format!("{x:.0}")).unwrap_or_else(|| "n/a".into());
            w(&format!(
                "Stock limits : PPT {} W, TDC {} A, EDC {} A; sustained {}",
                n0(fp),
                n0(ft),
                n0(fe),
                smu.read_sustained_limits().map(|(p, t)| format!("{p} W / {t} C")).unwrap_or_else(|| "n/a".into())
            ));
            w(&format!(
                "Scalar       : {}   boost limit {} MHz",
                smu.read_scalar().map(|v| format!("{v:.2}")).unwrap_or_else(|| "n/a".into()),
                smu.read_boost_limit_mhz().map(|v| v.to_string()).unwrap_or_else(|| "n/a".into())
            ));
            w(&format!(
                "Curve Opt.   : {}",
                amd.cores()
                    .iter()
                    .map(|c| format!(
                        "{}={}",
                        c.label(),
                        smu.read_curve_optimizer(c.ccd, c.core_in_ccd).map(|v| v.to_string()).unwrap_or_else(|| "?".into())
                    ))
                    .collect::<Vec<_>>()
                    .join("  ")
            ));
            w(&format!(
                "Table        : v0x{:08X} at 0x{:X} size 0x{:X} layout {}",
                smu.table_version(),
                smu.table_address(),
                smu.table_size(),
                smu.layout().map(|l| l.name.to_string()).unwrap_or_else(|| "unknown".into())
            ));
            if let Some(t) = if smu.refresh_table() { smu.table() } else { None } {
                w(&format!(
                    "  limits     : PPT {}/{} W  TDC {}/{} A  EDC {}/{} A  THM {} C  socket {} W",
                    trim_2(smu.ppt_limit()),
                    trim_2(smu.ppt_value()),
                    trim_2(smu.tdc_limit()),
                    trim_2(smu.tdc_value()),
                    trim_2(smu.edc_limit()),
                    trim_2(smu.edc_value()),
                    trim_2(smu.thm_limit()),
                    trim_2(smu.socket_power())
                ));
                let mut line = String::from("  table[0..63]:");
                for (i, v) in t.iter().take(64).enumerate() {
                    if i % 8 == 0 {
                        let _ = write!(line, "\r\n    {i:>3}:");
                    }
                    let _ = write!(line, " {}", trim_3_10(*v));
                }
                w(&line);
            } else {
                w(&format!("  table read failed: {}", smu.last_table_error().unwrap_or_default()));
            }
        }
        w(&format!(
            "Temperature  : {} C   VID {} V   max core {:.0} MHz",
            amd.read_temperature().map(|v| format!("{v:.1}")).unwrap_or_else(|| "n/a".into()),
            amd.read_core_vid().map(|v| format!("{v:.3}")).unwrap_or_else(|| "n/a".into()),
            amd.read_max_core_mhz()
        ));
        w(&format!(
            "BCLK         : {} MHz ({})",
            hw.measure_bclk().map(|v| format!("{v:.3}")).unwrap_or_else(|| "n/a".into()),
            hw.bclk().map(|b| b.status().to_string()).unwrap_or_default()
        ));
        let _ = hw.read_live();
        native::sleep_ms(500);
        let live = hw.read_live();
        w(&format!(
            "Live         : {} C, {} MHz, VID {} V, {} W",
            opt(live.package_temp_c),
            opt_fmt(live.core_mhz, 1),
            opt_fmt(live.core_vid, 3),
            opt_fmt(live.package_watts, 1)
        ));
    }
    w("");
    w(&format!("SMBus        : {}", hw.smbus_status()));
    for d in hw.dimms() {
        let (pv, pq, pp) = d.read_power_mw();
        w(&format!(
            "{}: SPD 0x{:02X} PMIC {}  VDD {} VDDQ {} VPP {}  power VDD {} VDDQ {} VPP {} mW",
            d.slot_name(),
            d.spd_address(),
            if d.has_pmic() { format!("0x{:02X} {}", d.pmic_address(), d.pmic_vendor()) } else { "none".into() },
            opt_fmt(d.read_vdd(), 3),
            opt_fmt(d.read_vddq(), 3),
            opt_fmt(d.read_vpp(), 3),
            opt_fmt(pv, 0),
            opt_fmt(pq, 0),
            opt_fmt(pp, 0)
        ));
        if d.has_pmic() {
            w(&format!("  calibration: {}", d.calibration_note()));
            let mut line = String::from("  PMIC regs 0x00-0x3F:");
            for r in 0..0x40u8 {
                if r % 16 == 0 {
                    let _ = write!(line, "\r\n    {r:02X}:");
                }
                match d.read_register(r) {
                    Some(v) => {
                        let _ = write!(line, " {v:02X}");
                    }
                    None => line.push_str(" --"),
                }
            }
            w(&line);
            let mut adc = String::from("  PMIC ADC sweep (select 0..15 -> raw):");
            for sel in 0..16 {
                let _ = write!(adc, " {sel}={}", d.read_adc(sel).map(|b| b.to_string()).unwrap_or_else(|| "--".into()));
            }
            w(&adc);
        }
        let mut spd = String::from("  SPD5118 regs 0x00-0x0F:");
        for r in 0..0x10u8 {
            match d.read_spd_register(r) {
                Some(v) => {
                    let _ = write!(spd, " {v:02X}");
                }
                None => spd.push_str(" --"),
            }
        }
        w(&spd);
    }
    w("");
    w("Settings:");
    for s in hw.settings().iter() {
        w(&format!(
            "  {:<16} {:<34} {:<34} = {} {} {}",
            s.id,
            s.name,
            if s.available { s.range_text() } else { "N/A".into() },
            if s.available { s.current_text() } else { "N/A".into() },
            s.unit,
            if let Some(label) = &s.disabled_label {
                format!("[{label}]")
            } else if s.read_only() {
                "[read-only]".to_string()
            } else {
                String::new()
            }
        ));
    }
    Ok(())
}
