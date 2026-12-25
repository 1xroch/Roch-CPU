//! AMD's SMBus controller, driven here because the kernel will not.
//!
//! The memory modules' supplies are set over this bus, and the kernel's `i2c_piix4` normally drives
//! it, with its lock keeping every user in turn. On some boards the firmware's ACPI tables claim the
//! controller's ports too, and the kernel then refuses its own driver ("ACPI: OSL: Resource
//! conflict", as on the Gigabyte X870 AORUS TACHYON ICE), so there is no adapter to go through. Only
//! then is it driven directly, as the Windows build and Roch Viewer do, under the lock the Roch tools
//! share for this bus. What may be addressed is the same either way: see `direct::smbus_is_allowed`.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use super::super::KernelSmbus;
use super::super::port_policy::PortIo;

/// The adapter number that means this controller, which no kernel adapter has.
pub const ADAPTER: u32 = u32::MAX;
/// How the kernel names its adapters for it, when it has them.
pub const KERNEL_ADAPTER_PREFIX: &str = "SMBus PIIX4 adapter";
/// The controller's PCI vendor and device, at 00:14.0 on every Zen platform.
pub const PCI_ID: u32 = 0x790B_1022;
/// Its ports: the FCH has no BAR for them, and every BIOS seen so far leaves the default.
pub const BASE: u16 = 0x0B00;

const STATUS: u16 = BASE;
const CONTROL: u16 = BASE + 0x02;
const COMMAND: u16 = BASE + 0x03;
const ADDRESS: u16 = BASE + 0x04;
const DATA0: u16 = BASE + 0x05;
const DATA1: u16 = BASE + 0x06;
/// Holds the semaphore the controller shares with the firmware's own microcontroller.
const SEMAPHORE: u16 = BASE + 0x08;

const BUSY: u8 = 0x01;
const DONE: u8 = 0x02;
const NO_ANSWER: u8 = 0x04;
const ERRORS: u8 = 0x1C;
const START: u8 = 0x40;
const BYTE_DATA: u8 = 0x08;
const WORD_DATA: u8 = 0x0C;
/// Set to ask for the semaphore, and reads back set once it is held.
const TAKE: u8 = 0x10;
const GIVE_BACK: u8 = 0x20;

/// The longest a transfer takes: a word at 100 kHz is half a millisecond, and a slave may stretch it.
const TIMEOUT: Duration = Duration::from_millis(64);
/// How often the semaphore is asked for, a millisecond apart.
const SEMAPHORE_ATTEMPTS: u32 = 100;

/// One transfer, holding the semaphore as `i2c_piix4` does.
pub fn transfer(io: &mut dyn PortIo, address: u8, transfer: KernelSmbus) -> Result<u16> {
    if io.inb(STATUS) == 0xFF {
        bail!("The SMBus controller does not answer at I/O 0x{BASE:04X}.");
    }
    let mut held = io.inb(SEMAPHORE);
    for attempt in 1.. {
        io.outb(SEMAPHORE, held | TAKE);
        held = io.inb(SEMAPHORE);
        if held & TAKE != 0 {
            break;
        }
        if attempt == SEMAPHORE_ATTEMPTS {
            bail!("The firmware is keeping the SMBus controller to itself.");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let result = run(io, address, transfer);
    io.outb(SEMAPHORE, held | GIVE_BACK);
    result
}

/// The status bits stay set until they are written back, so they are cleared on the way in and on the
/// way out.
fn run(io: &mut dyn PortIo, address: u8, transfer: KernelSmbus) -> Result<u16> {
    let (protocol, read, register, data) = match transfer {
        KernelSmbus::ReadByte { register } => (BYTE_DATA, true, register, 0),
        KernelSmbus::ReadWord { register } => (WORD_DATA, true, register, 0),
        KernelSmbus::WriteByte { register, value } => (BYTE_DATA, false, register, u16::from(value)),
        KernelSmbus::WriteWord { register, value } => (WORD_DATA, false, register, value),
    };
    let status = io.inb(STATUS);
    if status != 0 {
        io.outb(STATUS, status);
        let left = io.inb(STATUS);
        if left != 0 {
            bail!("The SMBus controller is busy (status 0x{left:02X}).");
        }
    }

    let [low, high] = data.to_le_bytes();
    let mut request = vec![(ADDRESS, address << 1 | u8::from(read)), (COMMAND, register)];
    if !read {
        request.push((DATA0, low));
        if protocol == WORD_DATA {
            request.push((DATA1, high));
        }
    }
    for &(port, value) in &request {
        io.outb(port, value);
    }
    // ACPI code in the firmware can use the controller too and takes no lock of ours. These are supply
    // voltages, so nothing starts unless what is about to be sent is what was asked for.
    if request.iter().any(|&(port, value)| io.inb(port) != value) {
        bail!("Something else is using the SMBus controller. Nothing was sent.");
    }
    io.outb(CONTROL, protocol | START);

    let started = Instant::now();
    let status = loop {
        // Before the first look too: the busy bit takes a moment to come up.
        std::thread::sleep(Duration::from_micros(100));
        let status = io.inb(STATUS);
        if status & BUSY == 0 && status & (DONE | ERRORS) != 0 {
            break status;
        }
        if started.elapsed() >= TIMEOUT {
            break status;
        }
    };
    let done = status & (BUSY | ERRORS) == 0 && status & DONE != 0;
    let value = match (done && read, protocol) {
        (true, WORD_DATA) => u16::from_le_bytes([io.inb(DATA0), io.inb(DATA1)]),
        (true, _) => u16::from(io.inb(DATA0)),
        _ => 0,
    };
    io.outb(STATUS, status);
    if done {
        Ok(value)
    } else if status & NO_ANSWER != 0 {
        bail!("Nothing answers at SMBus address 0x{address:02X}.")
    } else {
        bail!("The SMBus transfer at 0x{address:02X} failed (status 0x{status:02X}).")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A controller with one device: 256 registers at `address`.
    struct Fake {
        address: u8,
        registers: [u8; 256],
        ports: [u8; 9],
        stuck: bool,
        /// The firmware has the semaphore.
        taken: bool,
        /// A port something else writes to as well, and its value.
        meddled: Option<(u16, u8)>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                address: 0x48,
                registers: std::array::from_fn(|i| i as u8),
                ports: [0; 9],
                stuck: false,
                taken: false,
                meddled: None,
            }
        }
    }

    impl PortIo for Fake {
        fn inb(&mut self, port: u16) -> u8 {
            self.ports[(port - BASE) as usize]
        }
        fn outb(&mut self, port: u16, value: u8) {
            let at = (port - BASE) as usize;
            if port == STATUS {
                if !self.stuck {
                    self.ports[at] &= !value;
                }
                return;
            }
            if port == SEMAPHORE {
                let held = value & GIVE_BACK == 0 && value & TAKE != 0 && !self.taken;
                self.ports[at] = if held { TAKE } else { 0 };
                return;
            }
            self.ports[at] = value;
            if let Some((_, other)) = self.meddled.filter(|&(meddled, _)| meddled == port) {
                self.ports[at] = other;
            }
            if port != CONTROL || value & START == 0 {
                return;
            }
            assert_eq!(self.ports[8], TAKE, "started without the semaphore");
            let [_, _, _, command, address, low, high, ..] = self.ports;
            if address >> 1 != self.address {
                self.ports[0] = NO_ANSWER;
                return;
            }
            let (register, word) = (command as usize, value & WORD_DATA == WORD_DATA);
            if address & 1 == 1 {
                self.ports[5] = self.registers[register];
                self.ports[6] = if word { self.registers[register + 1] } else { 0xEE };
            } else {
                self.registers[register] = low;
                if word {
                    self.registers[register + 1] = high;
                }
            }
            self.ports[0] = DONE;
        }
    }

    #[test]
    fn bytes_and_words_go_both_ways_and_leave_the_status_clear() {
        let mut fake = Fake::new();
        assert_eq!(transfer(&mut fake, 0x48, KernelSmbus::ReadByte { register: 0x21 }).unwrap(), 0x21);
        assert_eq!(transfer(&mut fake, 0x48, KernelSmbus::ReadWord { register: 0x05 }).unwrap(), 0x0605);
        assert_eq!(transfer(&mut fake, 0x48, KernelSmbus::WriteByte { register: 0x21, value: 0x78 }).unwrap(), 0);
        assert_eq!((fake.registers[0x21], fake.registers[0x22]), (0x78, 0x22));
        transfer(&mut fake, 0x48, KernelSmbus::WriteWord { register: 0x30, value: 0x1234 }).unwrap();
        assert_eq!((fake.registers[0x30], fake.registers[0x31]), (0x34, 0x12));
        assert_eq!((fake.ports[0], fake.ports[8]), (0, 0));
    }

    #[test]
    fn nothing_is_sent_while_something_else_uses_the_controller() {
        let write = KernelSmbus::WriteByte { register: 0x21, value: 0x78 };
        for (port, value) in [(ADDRESS, 0x92), (COMMAND, 0x23), (DATA0, 0xFF)] {
            let mut fake = Fake::new();
            fake.meddled = Some((port, value));
            assert!(transfer(&mut fake, 0x48, write).is_err());
            assert_eq!((fake.registers[0x21], fake.registers[0x23], fake.ports[8]), (0x21, 0x23, 0));
        }
        let mut fake = Fake::new();
        fake.taken = true;
        let error = transfer(&mut fake, 0x48, write).unwrap_err();
        assert!(error.to_string().contains("firmware"), "{error}");
        assert_eq!(fake.registers[0x21], 0x21);
    }

    #[test]
    fn an_address_nothing_answers_at_is_an_error_and_the_next_transfer_works() {
        let mut fake = Fake::new();
        let error = transfer(&mut fake, 0x4F, KernelSmbus::ReadByte { register: 0 }).unwrap_err();
        assert!(error.to_string().contains("Nothing answers"), "{error}");
        assert_eq!(transfer(&mut fake, 0x48, KernelSmbus::ReadByte { register: 7 }).unwrap(), 7);
    }

    #[test]
    fn a_controller_that_is_not_there_or_stays_busy_is_left_alone() {
        let mut fake = Fake::new();
        fake.ports[0] = 0xFF;
        assert!(transfer(&mut fake, 0x48, KernelSmbus::ReadByte { register: 0 }).is_err());
        fake.ports[0] = BUSY;
        fake.stuck = true;
        let error = transfer(&mut fake, 0x48, KernelSmbus::ReadByte { register: 0 }).unwrap_err();
        assert!(error.to_string().contains("busy"), "{error}");
        assert_eq!(fake.ports[1..], [0; 8], "nothing was started");
    }
}
