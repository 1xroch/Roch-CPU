> Detailed reference retained from the previous README. Historical version notes and screenshots may describe older builds; see the [current README](../README.md) for installation and source version.

<img src="../assets/mark.png" alt="Roch" width="96">

# Roch CPU

CPU and memory tuning for **Intel LGA1700** (12th/13th/14th Gen on any 600/700-series board), LGA2066 and
**AMD Ryzen** (Zen 2–Zen 5, AM4/AM5). One dark window, typeable values, a log — the third Roch
Studio tool, next to [Roch GPU](https://github.com/1xroch/Roch-GPU) and
[Roch Viewer](https://github.com/1xroch/Roch-Viewer).

It began as a re-creation of the reference tuning tool that does not need an MSI board. Almost everything
it does goes through interfaces every LGA1700 CPU and every Intel 600/700-series chipset expose
the same way, so it does not care who made the board.

<p align="center">
<img src="../screenshot.png" alt="Roch CPU on an Intel LGA1700 board" height="600">
&nbsp;&nbsp;
<img src="../screenshot-amd.png" alt="Roch CPU on an AMD AM5 board" height="600">
</p>

<p align="center"><sub>The same window on Intel and on AMD. The rows follow the CPU: OC mailbox
voltages and board rails on one, the SMU's limits and Curve Optimizer on the other.</sub></p>

> Writing ratios and voltages can crash the machine, corrupt work in progress, and in the extreme
> damage hardware. Nothing here persists across a reboot, but a bad value is live the moment you
> press Apply.

## What's new in 1.0.1

* **Base clock and CPU VDD2 are settable** on MSI 600/700-series boards, through the clock
  generator and regulator on the EC's I²C bus, measured after every step.
* Apply and Reset run off the UI thread, so the window stays live while a change is measured.
* Voltage rows re-read as the window refreshes; a bad read at launch no longer sticks.
* The title bar's close and minimise buttons are visible again, on a grey bar.
* `--help` lists the diagnostics. The EC probes that could hang the board are gone.

## What it drives

### Intel

| Control | Path | Works on |
|---|---|---|
| CPU ratio (all-core), and per P-core / per E-core cluster | MSR 0x1AD / 0x650, plus the per-core ratio ceiling (OC mailbox 0x1C/0x1D) on every core | unlocked multiplier (Z-series + K CPU). Elsewhere *OC Lock* rejects the write and the window says so |
| E-core ratio | MSR 0x650 | same |
| Ring ratio | OC mailbox + MSR 0x620 (the MSR alone is ignored on Alder/Raptor Lake) | same |
| CPU Core voltage override | Renesas regulator over the MSI EC I²C mailbox, then Intel OC mailbox domain 0 | tested Z790MPOWER and supported MSI 600/700-series boards with a Nuvoton EC; both targets are read back and Vcore is measured |
| E-core L2 / SA / GT voltage, offset or override | Intel OC mailbox (MSR 0x150) over the CPU's SVID path. There is no Ring voltage row: on LGA1700 the ring runs on the Vcore rail | every board, **if the VRM follows SVID**. On Raptor Lake SA is domain 4 and E-core L2 domain 5; published tables often say 3 |
| PL1 / PL2 power limits, PL1 time window | MSR 0x610. The window has four steps per doubling, so the nearest is used | every board unless locked in BIOS |
| Base clock | the board's clock generator, over the EC's I²C mailbox | MSI 600/700-series with a Nuvoton EC. Read-only elsewhere |
| CPU VDD2 | the board's regulator, over the same mailbox | same boards; clamped to 1.100–1.450 V |
| DDR5 VDD / VDDQ / VPP per DIMM | the PMIC on each module over the PCH SMBus | any board leaving the SMBus visible. Vendor-locked (*secure mode*) PMICs read but refuse writes |
| Measured Vcore, VDD2 and AUX | Super I/O over LPC (Nuvoton NCT6683/6686/6687, NCT679x, ITE IT86xx/87xx) | boards with one of those chips; elsewhere the rail check is skipped and the tool still runs |

Everything above except the rail measurement is a CPU or chipset feature, so it behaves the same on
ASUS, ASRock, Gigabyte and MSI. The Super I/O is the one board-specific piece, and only the Nuvoton
EC path (MSI) has been exercised on real hardware — the banked Nuvoton and ITE paths are written
from the documented register layouts and are untested. An unrecognised chip is not an error: the
tool runs and says in the log what it found.

#### Core X (LGA2066)

Read and write-tested on an i9-10900X (Cascade Lake-X) on an MSI X299 PRO:

* Mailbox domain 0 is the cores, 2 the mesh, 3 the uncore; 1, 4 and 5 answer "not supported". The
  uncore takes an offset, which the board's own sensor follows (+16 mV asked, +16 mV measured), and
  refuses a fixed voltage with status 2.
* A core offset or fixed voltage written once reaches every core: all ten VIDs moved together.
* Mailbox 0x1C/0x1D hold each core's own ratio limit (x45 to x47 as shipped). 0x18, the turbo
  control word LGA1700 also wants changed, is an unknown command.
* The turbo table falls with active cores (x47 for two, x43 for all ten), so the per-core dialog
  leaves it alone unless a limit is above all of it. Raising it the way LGA1700 does would turn
  lowering one core into an all-core overclock of the rest.
* The core voltage never appears on a board sensor. Super I/O input 0, Vcore elsewhere, is VCCIN
  on the X299 PRO; the bar above the rows shows the CPU's VID instead, and names it so.
* Counting core cycles puts the base clock 0.2-0.3 % low here (99.65 MHz against 99.89 from the TSC
  and CPU-Z), so the TSC figure is shown until the two part by more than 0.6 %.

### AMD

Every row is a message to the SMU — the same mailbox Ryzen Master, ZenStates and the BIOS use, so
it does not care who made the board.

| Control | Path |
|---|---|
| PPT / TDC / EDC | RSMU `SetPPTLimit` / `SetTDCVDDLimit` / `SetEDCVDDLimit`, MP1 fallback. PBO must be on in the BIOS or the SMU rejects it |
| Thermal limit (Tctl max) | RSMU `SetTctlMax` |
| PBO scalar | `SetPBOScalar` / `GetPBOScalar`, 1x–10x |
| Curve Optimizer, all cores and per core | `SetAllDldoPsmMargin` / `SetDldoPsmMargin`, read back per core. Cores are numbered as the SMU numbers them, from the fuse map |
| FMax | `GetBoostLimitFrequency` / `SetBoostLimitFrequencyAllCores`, Zen 4+ |
| DDR5 VDD / VDDQ / VPP | the DIMM PMIC over the FCH SMBus, same as Intel |

Supported: Matisse / Vermeer / Raphael / Granite Ridge and their Threadripper and EPYC siblings,
Zen / Zen+ with fewer rows, and the Renoir-to-Strix APUs (untested). An unknown generation is
reported in the header and nothing is written until the SMU answers a test message.

The mailbox addresses, message numbers, Curve Optimizer core addressing and fuse map come from
Ivan Rusanov's **[ZenStates-Core](https://github.com/irusanov/ZenStates-Core)**, the library
behind ZenStates and SMUDebugTool; without his years of SMU work none of this would exist.
Nothing was copied — see [the notices](../THIRD-PARTY-NOTICES.md).

**PPT / TDC / EDC read-back needs [PawnIO](https://pawnio.eu) on Windows** (on Linux, [a boot option](linux.md#ryzen-the-limits-in-force)). No SMU message reports the limit
in force; every tool that shows it reads the power table the SMU publishes in DRAM, which needs a
driver that can map arbitrary physical memory. The bundled WinRing0 cannot. With PawnIO installed
Roch CPU loads the signed `RyzenSMU` module and shows the real numbers; without it those rows
start as *Auto* and show what you last wrote. Roch CPU never installs PawnIO itself.

## If a voltage change does nothing

A CPU voltage can be set through the Intel OC mailbox or through a board-specific VRM interface.
On the tested Z790MPOWER, the mailbox alone is not enough: it accepts and reads back a new target
without moving the physical rail. MSI Dragon Power first selects page 0 of the Renesas regulator at
EC-I²C address `0xC6`, writes the millivolt target to register `0x21`, selects override mode in
register `0xF0`, and only then writes Intel OC mailbox domain 0. Roch CPU follows that same order.

The CPU Core row reads the regulator target, writes both stages, reads both back, and rolls the
regulator back if the CPU mailbox rejects the second stage. It then compares the requested target
with the rail measured by the Super I/O. A controlled 1.290 → 1.310 → 1.290 V test moved measured
Vcore +28 mV and -23 mV respectively, confirming the board path. `--vcore-test` provides the same
kind of measured check on another configuration.

## Base clock and CPU VDD2

Neither comes from the CPU: one is a synthesiser on the board, the other a voltage regulator, and
both sit on an I²C bus the embedded controller owns rather than on the PCH SMBus. Roch CPU reaches
them through the mailbox that EC exposes. The register layout came from watching the vendor tool's
driver; **the encodings did not** — those were established by measuring how the board responded,
and reading the base clock's off the trace gives the wrong answer entirely. See
`src/hw/ec_mailbox.rs`, `ec_clock_gen.rs`, `bclk_controller.rs` and `vdd2_rail.rs`, which carry the
detail, and [the notices](../THIRD-PARTY-NOTICES.md).

A wrong value here does not produce a wrong reading, it stops the machine. So nothing is computed
from an assumed zero point, the target is approached in small steps, and **every step is measured**
— base clock against the ACPI timer, which does not move with it, VDD2 at the board. Anything that
lands off target puts back the value found at start-up and stops.

**There is no ceiling on base clock.** Where a board gives up depends on the memory, the cache
ratio and how far the CPU is already pushed, and only the person at the machine knows it — so this
does not pretend to. Base clock scales the memory controller, the ring and the PCIe/DMI reference
together, so a little goes a long way and past a point the machine simply stops; above 105 MHz the
window asks for confirmation, which stops a typo rather than a decision. The one real limit is that
a reading the meter cannot confirm is treated as a fault and rolled back, because past that point
there is no way to know a write landed. VDD2 is clamped to **1.100–1.450 V**, where the raw byte
reaches past 3 V and would take the memory controller with it.

Measuring matters as much as setting: the TSC keeps reporting the boot-time base clock for ever,
and APERF/MPERF cancels out. Only counting unhalted core cycles against the ACPI timer sees a
change. `--bclk-test` prints all three side by side.

## Requirements

* Windows 10/11 x64, run **as administrator** (the manifest asks for elevation).
* No runtime: the Rust build is a single native executable.
* `WinRing0x64.sys` beside the executable; the build copies it.
  * Windows **Memory Integrity** or the vulnerable-driver blocklist may refuse to load it. The
    window then warns and every row reads N/A.
  * Defender sometimes flags it as a *HackTool*. It is a plain MSR / port-I/O driver; the bundled
    file's SHA-256 is in [the notices](../THIRD-PARTY-NOTICES.md).
  * The service is created on demand and removed on exit. A leftover from a killed instance is
    adopted and cleaned up by the next one.

## Building

```bash
build.cmd                   # dist\Roch CPU.exe plus the driver and pawnio folder
cargo test --release        # regression checks over simulated drivers
```

Needs the stable Rust toolchain for `x86_64-pc-windows-msvc`. `cargo build --release` alone
produces `target\release\roch-cpu.exe`; `build.cmd` renames it and copies its support files.

## Using it

* Setting rows show names and values. Hover individual writable settings for their allowed
  ranges and control notes. Type and press **Apply** (or Enter). Unavailable controls are hidden,
  except **CPU Core Voltage**, which remains visible
  and disabled with its detection reason when the core regulator cannot be verified.
  On supported MSI boards, one automatic startup check reads core page 0 and restores and
  verifies the previously selected regulator page without changing voltage or mode targets.
  A successful check enables the existing regulator-and-mailbox control before its first display.
  The startup result and failure details are recorded in **Log**. A failed check leaves the row
  disabled. While regulator page 1 is selected, target reads retain the last verified core page 0
  snapshot; ordinary refreshes do not switch pages.
* **0** restores what the row held when Roch CPU *started* - so if you raise a value, close the
  window and reopen it, that becomes the new starting point. Reboot to get back to BIOS values. A
  voltage goes back to the target and mode it started with, which is *Auto* where there was no
  target. On AMD, 0 in PPT / TDC / EDC writes the CPU's stock limit, whatever was in force at
  start-up.
  Use **Split DIMMs** to restore individual DIMM startup values, which may differ.
* Read-only rows refresh automatically. **Reset to Default** applies the existing default action
  only to changed available writable settings and clears unsaved drafts. Depending on the control,
  it restores a recorded startup value, Auto/adaptive behavior, or an existing CPU default;
  AMD power limits use stock limits and Curve Optimizer returns to zero. It does not reset
  factory BIOS settings.
* Voltage boxes show targets or **Auto**. The original header retains the board Vcore sensor
  reading and VID as separate values. Memory boxes show PMIC setpoints; additional sensor
  readout rows and allowed range/step hints are omitted from the main layout. Capability,
  exact supported-grid validation and per-control safety limits still apply.
* **Per-Core Ratio Table** (Intel) and **Curve Optimizer** (AMD) open the per-core dialogs.
* **Sync DIMMs** is the default and shows one shared target each for VDD, VDDQ and VPP.
  **Split DIMMs** shows each DIMM's targets separately. Sync links matching rails across DIMMs
  without linking those three rails to one another. Unequal current targets remain mixed until
  you edit a shared target. Changing mode or editing targets stages values only; **Apply**
  performs the existing hardware writes. Sync accepts only exact common supported targets and
  blocks a rail with an unavailable or read-only peer.
* **Log** explains every failure: a locked MSR, a rejected mailbox value, a PMIC in secure mode, an
  SMBus hidden by the BIOS, a driver Windows would not load.

## Safety

* There are no confirmation prompts on voltages (removed in 1.0.7). Every write is still
  range-checked, read back, and verified against the rail or the PMIC ADC where one exists.
* A voltage offset is refused while that rail is in override mode, and restoring a voltage
  returns it to the override the BIOS set, not to Auto: switching a fixed SA to adaptive
  voltage hard-froze the Z790MPOWER test system with overclocked DDR5.
* DDR5 PMIC register scales differ between kits — overclocking kits use 10 mV steps where JEDEC
  says 5 mV, which would double a voltage written with the wrong scale. Roch CPU calibrates every
  rail against the PMIC's own ADC at start-up, enables writing only where the scale matches, and
  verifies each write by reading back **and** re-measuring. A vendor-locked PMIC stays read-only.
* Base clock has no ceiling and VDD2 is clamped; both are approached in steps and measured after
  every one, with the start-up value put back if a step lands off target — see above.
* Nothing set here persists: a reboot returns to BIOS values.

## Diagnostics

`--help` lists them all. The useful ones: `--probe` writes a report of every register the tool
relies on (attach it when reporting a board that misbehaves), `--vcore-test` says plainly whether
the board follows the CPU, and `--sio-dump` / `--smbus-scan` / `--clkgen-dump` are the read-only
probes for porting to unfamiliar hardware.

## Verification notes (Intel, ASUS) and validation switches

Voltage requests are checked against the OC mailbox response. Rejected or ignored targets
produce an error and an attempt to restore the previous mailbox value. Ratio and power
register writes are also read back; the UI says **read back**, which verifies the stored
request, not sustained clocks or physical voltage. Live VID is shown separately from the
editable voltage target; VID is a CPU request, not a measured Vcore rail.
Supported Super I/O monitors provide a separate live Vcore reading. ASUS NCT6798D
detection uses chip ID `0xD42B` and verifies the monitor vendor ID before reading it.
Noisy rail samples report an unverified response without asserting a firmware cause.

On the validated ASUS Z790-A GAMING WIFI D4 configuration, CPU Core uses ASUS's
Global Core SVID Manual mode through the installed ASUS control service. Complete
mode/target/offset readback and rollback protect against a partially applied request.
The live Vcore reading comes from ASUS hardware monitoring. A 1.300 V target produced
about 1.341 V measured in testing; requested voltage is not a promise of exact rail voltage.
The ASUS voltage row labels the editable value as a target and shows measured Vcore
and its difference from the applied target immediately below. Unsaved edits are not
used as the comparison target, and no automatic compensation is applied.
The ASUS CPU VRM offset control has been removed. SA and CPU E-core L2 targets now
use the dedicated ASUS board controls, with rail-specific metadata validation,
complete state readback and rollback. Both were tested at 1.100 V and restored to
Auto: measured SA was about 1.089 V and L2 about 1.104 V. Their own sensor readings
are logged after applying; these are separate from Vcore.
Ring voltage uses ASUS Cache SVID with complete state readback and rollback. A
temporary 1.300 V request was verified in both ASUS state and the CPU cache-domain
register, then restored to Auto; ring ratio remained 50x. Ring and cores share
Vcore, so this is a requested target, not a separate measured ring supply.
Board rail rows require a validated sensor mapping. MSI VDD2/AUX channel labels
are no longer incorrectly displayed on the ASUS DDR4 board.
The original MSI regulator path is preserved. ASUS BCLK remains read-only: the vendor
target accepted changes in testing while the physical clock stayed unchanged.
See [ASUS validation notes](asus-z790-validation.md) for results and dependencies.

When a hypervisor is detected, the app warns that register values may be virtualized.
Windows VBS/Memory Integrity and BIOS policy can restrict tuning. The app does not disable
security features or bypass BIOS locks. See [Intel's VBS compatibility guidance](https://www.intel.com/content/www/us/en/support/articles/000093813/processors/processor-utilities-and-programs.html).

`--probe` collects readings without tuning writes. `--intel-audit` collects per-thread
register data. `--intel-validate 1.3` is an explicit hardware test: it briefly lowers the
P-core ceiling under a single-thread load, tests the current E-core table and a 1.300 V
mailbox target, and restores the captured P-core and voltage settings. It refuses to run
with another Roch CPU instance open. When a Vcore monitor is available, it also records
settled measurements before the override, with it applied, and after restoration.
Voltage readback alone does not establish physical Vcore.

Ring control uses MSR `0x620` and additionally updates a populated ring mailbox domain.
A completely empty domain no longer causes a verified ring-register write to be rolled
back. This preserves the mailbox path used on MSI boards. `--ring-validate` briefly lowers
the ring ceiling, checks the running ring ratio, and restores the original register. It
requires one Roch CPU instance and writes `ring-validation.txt` beside the executable.
The running P-core, E-core and ring ratios are in HWiNFO or `--probe`; the window shows the limits.

E-core control preserves unused zero entries in the turbo table. Boards exposing a
single active entry update that entry; fully populated tables continue to update all
groups. MSR `0x650` and the ratio ceiling are written on every E-core cluster.

The Per-Core Ratio window sets each P-core's and each E-core cluster's own ratio ceiling
(OC mailbox `0x1D`, run on that core). Clusters are found from the CPU's L2 cache
topology, not assumed. A failed write puts every changed limit back.

When Hyper-V is active, the app checks Windows event 12550 from the current boot.
If Windows explicitly reports restricted writes to the voltage mailbox, voltage rows
are disabled with the recorded cause. This leaves P-core and ring control available.
Old events from previous boots do not disable controls. `--windows-audit` exports this
evidence without opening the kernel driver. `--ecore-validate 44` briefly tests the E-core
target and restores its table; it requires one instance and permits at most a one-step
increase above the current ceiling, with an absolute test maximum of 44.

Regression checks use a simulated driver and never open the hardware driver:

```bat
cargo test --release
```

`Roch CPU.exe --ui-preview [--dark]` opens the window with sample rows and no hardware access.

## Layout

```
src/RochPower/Hardware   WinRing0 client, Intel MSR/CPU + OC mailbox, AMD CPU + SMU mailbox,
                         PCH/FCH SMBus, DDR5 PMIC, SMBIOS, BCLK meter, Super I/O,
                         EC I²C mailbox + clock generator + VDD2 regulator
src/RochPower/Core       settings model, hardware model (picks the Intel or AMD rows)
src/RochPower/UI         theme, main window, per-core and Curve Optimizer dialogs, log window
drivers/                 WinRing0x64.sys; pawnio/RyzenSMU.bin (optional)
```

`IKernelDriver` is the only thing the rest of the code talks to, so another ring-0 backend can be
dropped in without touching the UI.
