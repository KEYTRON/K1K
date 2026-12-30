//! Architecture interface for common kernel code.
//!
//! The selected backend supplies CPU operations, interrupt handling, context
//! switching and platform devices. The current address and frame types still
//! come from the x86_64 paging library. The page-table implementation itself
//! remains in mm::vmm, with physical frame allocation in mm::pmm.

#[cfg(target_arch = "x86_64")]
mod x86_64;

#[cfg(target_arch = "x86_64")]
pub use self::x86_64::{
    clock, context, cpu, early_init as init_early, interrupts, ipi, irq, pci, percpu, qemu_exit,
    rng, rtc, serial, smp, syscall, trap,
};

#[cfg(target_arch = "x86_64")]
pub use self::interrupts::{halt_once as hlt, without_interrupts};
#[cfg(target_arch = "x86_64")]
pub use ::x86_64::{
    PhysAddr, VirtAddr, instructions::interrupts::int3 as breakpoint, structures::paging::PhysFrame,
};

/// Initialize the BSP's syscall and interrupt hardware after memory and
/// scheduler initialization.
#[cfg(target_arch = "x86_64")]
pub fn init_bsp() {
    syscall::init();
    interrupts::init();
}

#[cfg(target_arch = "x86_64")]
pub use self::cpu::{port_in, port_out};

/// # Safety
/// The caller must be authorized to access this device and width.
#[cfg(not(target_arch = "x86_64"))]
pub unsafe fn port_in(_port: u16, _width: u64) -> Result<i64, i64> {
    Err(crate::syscall::ENOSYS)
}

/// # Safety
/// The caller must be authorized to access this device and width.
#[cfg(not(target_arch = "x86_64"))]
pub unsafe fn port_out(_port: u16, _width: u64, _value: u64) -> Result<(), i64> {
    Err(crate::syscall::ENOSYS)
}
