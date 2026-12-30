//! CPU operations needed by the scheduler.

use x86_64::VirtAddr;
use x86_64::registers::control::{Cr3, Cr3Flags};
use x86_64::structures::paging::PhysFrame;

/// The top of the stack the boot context belongs to.
#[inline(always)]
pub fn boot_stack_top() -> u64 {
    let sp: u64;
    unsafe {
        core::arch::asm!("mov {0}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags))
    };
    sp | 15
}

#[inline]
pub fn set_kernel_stack(top: u64) {
    super::gdt::set_kernel_stack(VirtAddr::new(top));
}

/// Activate the supplied page-table root if it differs from the current one.
///
/// # Safety
/// The root must identify a valid address space with the kernel mapped.
#[inline]
pub unsafe fn activate_address_space(root: PhysFrame) {
    if Cr3::read().0 != root {
        unsafe { Cr3::write(root, Cr3Flags::empty()) };
    }
}

/// Perform port I/O after the caller has checked its capability and range.
///
/// # Safety
/// The caller must be authorized to access this device and width.
#[inline]
pub unsafe fn port_in(port: u16, width: u64) -> Result<i64, i64> {
    use x86_64::instructions::port::Port;
    unsafe {
        match width {
            1 => Ok(Port::<u8>::new(port).read() as i64),
            2 => Ok(Port::<u16>::new(port).read() as i64),
            4 => Ok(Port::<u32>::new(port).read() as i64),
            _ => Err(crate::syscall::EINVAL),
        }
    }
}

/// # Safety
/// The caller must be authorized to access this device and width.
#[inline]
pub unsafe fn port_out(port: u16, width: u64, value: u64) -> Result<(), i64> {
    use x86_64::instructions::port::Port;
    unsafe {
        match width {
            1 => Port::<u8>::new(port).write(value as u8),
            2 => Port::<u16>::new(port).write(value as u16),
            4 => Port::<u32>::new(port).write(value as u32),
            _ => return Err(crate::syscall::EINVAL),
        }
    }
    Ok(())
}
