//! The SMBus on Linux: the kernel's own adapter (`i2c_i801` on Intel, `i2c_piix4` on AMD), through
//! `/dev/i2c-N`. The kernel driver owns the controller's registers, so driving them directly as
//! the Windows build does would collide with its transfers; going through the adapter puts every
//! transfer under the kernel's lock instead. The one exception is an AMD controller the kernel refuses
//! its own driver for: see `linux::fch_smbus`.

use std::any::Any;
use std::sync::Arc;

use super::linux;
use super::smbus_i801::SmbusGlobalMutex;
use super::{BusHold, KernelDriver, KernelSmbus, Smbus};

pub struct SmbusKernel {
    drv: Arc<dyn KernelDriver>,
    adapter: u32,
    name: String,
    /// What Roch Viewer takes too. The kernel's lock covers one transfer, and only on its own adapter.
    mutex: Option<SmbusGlobalMutex>,
}

impl SmbusKernel {
    /// The adapter names the kernel gives the PCH and FCH SMBus controllers. On AMD the DIMMs sit
    /// on port 0 of the FCH's mux.
    const INTEL_PREFIX: &'static str = "SMBus I801 adapter";
    const AMD_PREFIX: &'static str = "SMBus PIIX4 adapter port 0";

    pub fn try_create(drv: Arc<dyn KernelDriver>, amd: bool) -> (Option<SmbusKernel>, String) {
        let prefix = if amd { Self::AMD_PREFIX } else { Self::INTEL_PREFIX };
        let Some(adapter) = linux::find_i2c_adapter(prefix) else {
            // On AMD the controller itself may still be there, with no kernel driver on it.
            if amd
                && linux::find_i2c_adapter(linux::fch_smbus::KERNEL_ADAPTER_PREFIX).is_none()
                && drv.read_pci_config(0, 0x14, 0, 0) == Some(linux::fch_smbus::PCI_ID)
            {
                let name = format!("AMD FCH SMBus at I/O 0x{:04X}, driven directly", linux::fch_smbus::BASE);
                let status = format!("{name}: the kernel has no adapter for it, as when the firmware claims its ports");
                return (Some(SmbusKernel::on(drv, linux::fch_smbus::ADAPTER, name)), status);
            }
            let driver = if amd { "i2c_piix4" } else { "i2c_i801" };
            return (None, format!("No kernel SMBus adapter named \"{prefix}...\" (is the {driver} module loaded?)."));
        };
        let name = linux::i2c_adapter_name(adapter).unwrap_or_else(|| prefix.to_string());
        let status = format!("kernel adapter i2c-{adapter}: {name}");
        (Some(SmbusKernel::on(drv, adapter, name)), status)
    }

    fn on(drv: Arc<dyn KernelDriver>, adapter: u32, name: String) -> SmbusKernel {
        SmbusKernel { drv, adapter, name, mutex: SmbusGlobalMutex::create() }
    }

    fn transfer(&self, address: u8, transfer: KernelSmbus) -> Option<u16> {
        // With no kernel adapter, nothing but this mutex keeps two tools' transfers apart.
        let _bus = if self.adapter == linux::fch_smbus::ADAPTER { Some(self.exclusive()?) } else { None };
        self.drv.kernel_smbus(self.adapter, address, transfer).ok()
    }
}

impl Smbus for SmbusKernel {
    fn description(&self) -> String {
        if self.adapter == linux::fch_smbus::ADAPTER {
            return self.name.clone();
        }
        format!("i2c-{} ({})", self.adapter, self.name)
    }
    fn read_byte(&self, address: u8, command: u8) -> Option<u8> {
        self.transfer(address, KernelSmbus::ReadByte { register: command }).map(|v| v as u8)
    }
    fn write_byte(&self, address: u8, command: u8, value: u8) -> bool {
        self.transfer(address, KernelSmbus::WriteByte { register: command, value }).is_some()
    }
    fn read_word(&self, address: u8, command: u8) -> Option<u16> {
        self.transfer(address, KernelSmbus::ReadWord { register: command })
    }
    fn exclusive(&self) -> Option<BusHold<'_>> {
        BusHold::take(self.mutex.as_ref(), 1000)
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::native::{NamedMutex, lock};
    use super::*;

    /// An FCH with one PMIC behind it, which notes for each transfer whether another tool could have
    /// had the bus at that moment.
    struct Fch {
        name: String,
        free_during: Mutex<Vec<bool>>,
    }

    /// Whether the mutex can be had by someone else: another thread stands in for another tool.
    fn is_free(name: &str) -> bool {
        let name = name.to_string();
        let other = move || {
            let mutex = NamedMutex::create(Some(&name)).unwrap();
            let free = mutex.wait(0);
            if free {
                mutex.release().unwrap();
            }
            free
        };
        std::thread::spawn(other).join().unwrap()
    }

    #[rustfmt::skip]
    impl KernelDriver for Fch {
        fn name(&self) -> String { "fake".into() }
        fn is_open(&self) -> bool { true }
        fn read_msr(&self, _: u32, _: i32) -> Option<u64> { None }
        fn write_msr(&self, _: u32, _: u64, _: i32) -> bool { false }
        fn read_io_port_byte(&self, _: u16) -> anyhow::Result<u8> { unreachable!() }
        fn read_io_port_word(&self, _: u16) -> anyhow::Result<u16> { unreachable!() }
        fn read_io_port_dword(&self, _: u16) -> anyhow::Result<u32> { unreachable!() }
        fn write_io_port_byte(&self, _: u16, _: u8) -> anyhow::Result<()> { unreachable!() }
        fn write_io_port_word(&self, _: u16, _: u16) -> anyhow::Result<()> { unreachable!() }
        fn write_io_port_dword(&self, _: u16, _: u32) -> anyhow::Result<()> { unreachable!() }
        fn read_pci_config(&self, _: u8, _: u8, _: u8, _: u16) -> Option<u32> { None }
        fn write_pci_config(&self, _: u8, _: u8, _: u8, _: u16, _: u32) -> bool { false }
        fn kernel_smbus(&self, _: u32, _: u8, _: KernelSmbus) -> anyhow::Result<u16> {
            lock(&self.free_during).push(is_free(&self.name));
            Ok(0x5A)
        }
        fn as_any(&self) -> &dyn Any { self }
    }

    fn bus(test: &str, adapter: u32) -> (SmbusKernel, Arc<Fch>) {
        let name = format!("RochCpuBusTest_{test}_{}", std::process::id());
        let drv = Arc::new(Fch { name: name.clone(), free_during: Mutex::default() });
        let mutex = Some(SmbusGlobalMutex::named(&name));
        (SmbusKernel { drv: drv.clone(), adapter, name: "test".into(), mutex }, drv)
    }

    #[test]
    fn a_controller_driven_directly_is_held_for_each_transfer() {
        let (bus, drv) = bus("raw", linux::fch_smbus::ADAPTER);
        assert_eq!(bus.read_byte(0x49, 0x30), Some(0x5A));
        assert_eq!(*lock(&drv.free_during), [false]);
        assert!(is_free(&drv.name), "and let go afterwards");
    }

    #[test]
    fn holding_the_bus_keeps_others_off_it_between_transfers() {
        for adapter in [linux::fch_smbus::ADAPTER, 3] {
            let (bus, drv) = bus(&format!("held{adapter}"), adapter);
            let held = bus.exclusive().expect("free");
            assert!(bus.write_byte(0x49, 0x30, 0x98));
            assert!(!is_free(&drv.name), "between the selection and the sample");
            assert!(bus.read_byte(0x49, 0x31).is_some());
            assert_eq!(*lock(&drv.free_during), [false, false]);
            drop(held);
            assert!(is_free(&drv.name));
        }
    }

    #[test]
    fn a_bus_another_tool_keeps_is_not_touched() {
        let (bus, drv) = bus("busy", linux::fch_smbus::ADAPTER);
        let other = NamedMutex::create(Some(&drv.name)).unwrap();
        std::thread::scope(|scope| {
            assert!(other.wait(0));
            assert_eq!(scope.spawn(|| bus.read_byte(0x49, 0x31)).join().unwrap(), None);
            other.release().unwrap();
        });
        assert!(lock(&drv.free_during).is_empty());
    }
}
