<img src="assets/mark.png" alt="Roch" width="96">

# Roch CPU 1.1.2

CPU and DDR5 memory tuning for Intel LGA1700 (12th–14th Gen), Intel LGA1851 (Core Ultra 200S and 200S Plus), Intel LGA2066 (Core X on X299) and AMD Ryzen, on Windows and Linux: ratios, voltages, power limits and Curve Optimizer in one compact light/dark window. Available controls depend on your hardware and BIOS.

## Install

1. Download the zip from [Releases](https://github.com/1xroch/Roch-CPU/releases).
2. Extract the whole folder; keep the driver and `pawnio` folder beside `Roch CPU.exe`.
3. Run `Roch CPU.exe` as administrator. Windows 10/11 x64; no runtime needed.

If Windows blocks the driver (Memory Integrity or the vulnerable-driver blocklist), tuning controls are unavailable.

### Linux

1. Download `Roch-CPU-<version>-linux-x86_64.tar.gz` from [Releases](https://github.com/1xroch/Roch-CPU/releases), extract it and run its `install.sh`; or build it (below) and run `packaging/linux/install.sh`. Either puts `rochcpu` in `~/.local/bin` and adds **Roch CPU** to your launcher.
2. Run it as your normal user. The window stays an ordinary Wayland or X11 app; a small helper (the same program, started through `pkexec`) does the register access as root and asks for your password at each launch. `sudo ~/.local/bin/rochcpu setup` once stops it asking (see [Linux notes](docs/linux.md#no-password-at-each-launch)).
3. `sudo rochcpu --probe` runs the diagnostics directly.

Needs polkit, and kernel lockdown off (it is usually tied to Secure Boot): lockdown refuses MSR and port access to every program. See [Linux notes](docs/linux.md).

## What's new in 1.1.2

- **Ryzen on Linux:** PPT, TDC, EDC and the temperature limit are read back as they stand, where the kernel allows it ([a boot option](docs/linux.md#ryzen-the-limits-in-force)), and the DDR5 rows work on boards whose firmware keeps the SMBus from the kernel, such as the Gigabyte X870 AORUS TACHYON ICE.
- **Voltage reset on Intel:** 0 and **Reset to Default** put back the voltage target and offset the BIOS had. An adaptive target used to be dropped, and so did an offset beside a fixed voltage.
- **DDR5 voltages** are no longer mixed up while another tool, such as Roch Viewer, reads the same module.
- **Fixes:** on Wayland the window no longer closes when the mouse is unplugged or switched away by a KVM, the Scale slider no longer runs away from the mouse, Intel-only commands say so on a Ryzen, and the window says when its helper has stopped.

## What's new in 1.1.1

- **Intel Core X (LGA2066, X299) support:** CPU, per-core and mesh ratios, core, mesh and uncore voltages, and power limits for Skylake-X and Cascade Lake-X. Write-tested on an i9-10900X and MSI X299 PRO.
- **PL1 Time Window:** how long the CPU may run above PL1, on every Intel platform here.
- **Opens where you closed it** (Windows), with a switch in Settings.
- **Base clock at startup:** Intel systems with no other base clock reading now measure it from the CPU's own cycle counter.


## What's new in 1.1.0

- **Intel LGA1700 live Base Clock (BCLK) control via OC mailbox:** boards without an external EC clock generator (such as MSI PRO Z790-P WIFI DDR4) now support live BCLK tuning through the Intel OC mailbox (`MSR 0x150` `CMD 0x22`/`0x23`), with bounded steps (`<= 2.0 MHz`, `<= 1.0 MHz` upward above 101 MHz), deadband nudge anchoring, cycle-counter verification against the ACPI PM timer, and automatic rollback on fault.
- **MSI Richtek RT3628AE core voltage control:** added EC-I2C `0x42` fixed-VID control so MSI boards using Richtek VRMs get working live CPU Core Voltage override with Vcore readback checks.
- **Live CPU telemetry bar:** shows live CPU package temperature, package power draw, and Vcore above the per-core ratio table (can be toggled off in Settings).
- **Disabled E-core detection:** hybrid Intel CPUs with E-cores disabled in BIOS now show E-Core Ratio visibly grayed out and read-only.
- **Settings window:** customize light/dark theme, color schemes, individual colors, font, scale, always-on-top, opacity, and the telemetry bar, matching Roch GPU and Roch Viewer.
- **Faster startup and smaller footprint:** pre-boot hardware and font initialization, skipped zero-EC busy-spins, lower idle CPU/RAM usage, and a smaller release binary.

## What's new in 1.0.9

- **Linux: no password at each launch.** `sudo rochcpu setup` installs a root-owned copy at `/usr/local/bin/rochcpu` and a polkit rule that lets you, and only you, start exactly that copy as the helper from your own desktop session. `rochcpu setup --status` says whether it is in place, and `sudo rochcpu setup --undo` removes it.
- **`--core-offset-probe`** retries putting the original offset back while the CPU answers busy, and says so plainly if it still cannot.

## Features

- **Intel:** P-core, E-core and ring ratios, per-core and per-E-core-cluster ratios, Core/E-core L2/SA/GT voltage and offset, PL1/PL2 and PL1's time window.
- **Arrow Lake (LGA1851):** the same ratios, per-core ratios, ring and power limits, plus the core voltage offset (with the BIOS's Undervolt Protection off). Arrow Lake has no E-core L2 rail and its iGPU is not on the OC mailbox, so those rows are not shown; a fixed core voltage is BIOS-only. D2D and NGU clocks are set at boot only, in the BIOS.
- **Core X (LGA2066, X299):** CPU ratio, per-core ratios, mesh ratio, core and mesh voltage and offset, uncore offset, PL1/PL2 and PL1's time window, every one write-tested on an i9-10900X and MSI X299 PRO. The core and mesh regulators are inside the CPU, so these need nothing from the board; the uncore takes an offset only, and base clock is read-only. Reset puts back the BIOS's whole turbo table and each core's own limit. Skylake-X uses the same registers but has not been run.
- **Board regulators:** on the Z890 AORUS TACHYON ICE (Linux), VCCSA and VNNAON through the board's PMBus regulators. Vcore stays the CPU's.
- **MSI boards:** CPU Core override through the board regulator (including Richtek RT3628AE at EC-I2C `0x42`), base clock (via external EC clock generator or Intel OC mailbox) and CPU VDD2, each measured after every step (Z690/Z790; not yet mapped on Z890).
- **Live telemetry & customization:** optional CPU temperature, power draw and Vcore bar above the per-core ratios, plus a Settings window for themes, colors, fonts, scale and opacity.
- **AMD Ryzen:** PPT, TDC, EDC, thermal limit, PBO scalar, FMax and Curve Optimizer (all-core and per-core) through the SMU. Optional [PawnIO](https://pawnio.eu) reads back the limits in force (on Linux, [a boot option](docs/linux.md#ryzen-the-limits-in-force) does).
- **DDR5:** per-DIMM or synced VDD, VDDQ and VPP, calibrated against each PMIC's own ADC and verified after every write.
- **Safety:** every write is read back, failed writes roll back, and **0** restores the value found at start-up (a Ryzen's PPT, TDC and EDC go to the CPU's stock limits). The Log explains anything rejected or unavailable.

A setting the BIOS locks or caps (for example the P-core ratio) cannot be raised from the operating system.

## Screenshot

<p align="center">
  <img src="screenshot.png" alt="Roch CPU on Intel LGA1700, Windows" width="320">
</p>

Values shown are examples, not tuning advice.

## Build from source

Install the stable Rust toolchain for `x86_64-pc-windows-msvc` ([rustup](https://rustup.rs) with the Visual Studio C++ build tools), then:

```bat
build.cmd
cargo test --release
```

`build.cmd` writes `dist\Roch CPU.exe` with its driver files; the tests use simulated hardware only.

On Linux, with stable Rust and polkit installed:

```sh
cargo build --release --locked
cargo test --release
packaging/linux/install.sh     # or run ./target/release/roch-cpu directly
```

`Roch CPU.exe --help` (`rochcpu --help` on Linux) lists the diagnostic switches: `--probe` writes a read-only hardware report, `--mailbox-scan` dumps the OC mailbox for a CPU this has not seen, `--write-test` checks every row on the real machine, and `--ui-preview` opens the window with sample data.

> Overclocking can cause crashes, data loss or hardware damage. Change one setting at a time and test stability; read-back does not prove a setting is stable.

## More

[Hardware reference and verification notes](docs/reference.md) · [Linux notes](docs/linux.md) · [ASUS validation](docs/asus-z790-validation.md) · [BCLK investigation](docs/b850mpower-bclk-investigation.md) · [Third-party notices](THIRD-PARTY-NOTICES.md) · [License](LICENSE)

## Credits

Ivan Rusanov's [ZenStates-Core](https://github.com/irusanov/ZenStates-Core) (AMD SMU reference), [OpenLibSys](THIRD-PARTY-NOTICES.md#winring0-driverswinring0x64sys) (WinRing0 driver), [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) (Super I/O reference), namazso's [PawnIO](https://pawnio.eu) and [PawnIO.Modules](https://github.com/namazso/PawnIO.Modules), and [ryzen_smu](https://gitlab.com/leogx9r/ryzen_smu).

Created by **Roch Studio / [@1xroch](https://x.com/1xroch)** · [YouTube](https://www.youtube.com/@MateoPcTech) | [X](https://x.com/1xroch) | [Discord](https://discord.gg/KfzExpKQHB)
