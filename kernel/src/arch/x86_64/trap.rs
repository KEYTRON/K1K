//! Common interrupt/exception entry. The asm stubs in `trap_stubs.s` push a
//! uniform frame and call `trap_dispatch`; this file decides what a vector
//! means: CPU exception (kill the task or panic), device IRQ, or spurious.

use core::arch::global_asm;
use x86_64::registers::control::Cr2;

use super::{apic, idt, interrupts, ipi, percpu};
use crate::{klog, println};

global_asm!(include_str!("trap_stubs.s"));

unsafe extern "C" {
    pub static trap_stub_table: [u64; 256];
}

/// Register file as saved by `trap_common` (lowest address first).
#[repr(C)]
#[derive(Debug)]
pub struct TrapFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

impl TrapFrame {
    pub fn from_user(&self) -> bool {
        self.cs & 3 == 3
    }
}

const EXCEPTION_NAMES: [&str; 32] = [
    "#DE divide error",
    "#DB debug",
    "NMI",
    "#BP breakpoint",
    "#OF overflow",
    "#BR bound range exceeded",
    "#UD invalid opcode",
    "#NM device not available",
    "#DF double fault",
    "coprocessor segment overrun",
    "#TS invalid TSS",
    "#NP segment not present",
    "#SS stack segment fault",
    "#GP general protection fault",
    "#PF page fault",
    "reserved",
    "#MF x87 floating point",
    "#AC alignment check",
    "#MC machine check",
    "#XM SIMD floating point",
    "#VE virtualization",
    "#CP control protection",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "#HV hypervisor injection",
    "#VC VMM communication",
    "#SX security",
    "reserved",
];

#[unsafe(no_mangle)]
extern "C" fn trap_dispatch(frame: &mut TrapFrame) {
    let vector = frame.vector as u8;
    let from_user = frame.from_user();
    // Ring 3 is the low two bits of the code selector. The scheduler needs to
    // know: see `PerCpu::in_user_trap`. Save the previous value so a nested
    // trap (an exception inside a handler) restores it rather than clobbering
    // it unconditionally.
    let saved_in_user_trap = percpu::get().in_user_trap;
    percpu::get().in_user_trap = from_user;
    match vector {
        0..=31 => exception(frame),
        idt::IRQ_TIMER => interrupts::on_timer(),
        ipi::IPI_VECTOR => ipi::on_ipi(),
        apic::SPURIOUS_VECTOR => {}
        _ => super::irq::on_vector(vector),
    }
    if from_user {
        // The IRQ handler has returned and sent EOI. If a reschedule was
        // deferred because this task was in user code (`on_tick` / `on_ipi`
        // set `resched` instead of calling `schedule()` while `in_user_trap`
        // was set), act on it now, at the trap return path (`ret_from_user`).
        // This is a safe point: the trap frame is fully built, EOI is done,
        // and the return chain through `trap_common`'s `swapgs; iretq`
        // resumes the exact user-space instruction that was interrupted.
        while crate::sched::take_deferred_resched() {
            // `schedule()` refuses to run while `in_user_trap` is set; clear
            // it for the switch. When this task is resumed — possibly on a
            // different CPU — the new CPU's flag is already false (that is a
            // precondition of `schedule()`), and we are about to return to
            // ring 3, so it stays false. The saved value belongs to the old
            // CPU and must not be written to the new one.
            percpu::get().in_user_trap = false;
            crate::sched::preempt_from_user();
        }
        // Returning to ring 3: `in_user_trap` must be false on this CPU.
        percpu::get().in_user_trap = false;
    } else {
        percpu::get().in_user_trap = saved_in_user_trap;
    }
    // Interrupts are still disabled here: interrupt gates cleared IF on
    // entry, and nothing on this path (including `schedule()` /
    // `finish_switch()` / `switch_context`) executed `sti`. `trap_common`
    // relies on this — an interrupt firing between its `swapgs` and `iretq`
    // would run the handler with the user GS base and corrupt it. `iretq`
    // atomically restores the ring-3 RFLAGS with IF=1.
}

fn exception(frame: &mut TrapFrame) {
    let vector = frame.vector as u8;
    let name = EXCEPTION_NAMES[vector as usize];
    match vector {
        1 | 2 | 3 => {
            klog!(
                "trap",
                "{} at {:#x} (cpu {})",
                name,
                frame.rip,
                percpu::cpu_id()
            );
            return;
        }
        14 => {
            let addr = Cr2::read_raw();
            if frame.from_user() {
                crate::sched::on_user_page_fault(addr, frame.error_code, frame.rip);
            }
            println!();
            println!(
                "!! #PF page fault: addr={:#x} error={:#x} cpu={}",
                addr,
                frame.error_code,
                percpu::cpu_id()
            );
            kernel_panic(name, frame);
        }
        _ => {
            if frame.from_user() {
                crate::sched::on_user_fault(name, frame.error_code, frame.rip);
            }
            kernel_panic(name, frame);
        }
    }
}

fn kernel_panic(what: &str, frame: &TrapFrame) -> ! {
    println!();
    println!("!! KERNEL TRAP on cpu {}: {}", percpu::cpu_id(), what);
    println!("   error code = {:#x}", frame.error_code);
    println!(
        "   rip={:#018x} cs={:#x} rflags={:#x}",
        frame.rip, frame.cs, frame.rflags
    );
    println!("   rsp={:#018x} ss={:#x}", frame.rsp, frame.ss);
    println!(
        "   rax={:#018x} rbx={:#018x} rcx={:#018x} rdx={:#018x}",
        frame.rax, frame.rbx, frame.rcx, frame.rdx
    );
    println!(
        "   rsi={:#018x} rdi={:#018x} rbp={:#018x}",
        frame.rsi, frame.rdi, frame.rbp
    );
    panic!("unrecoverable CPU exception in kernel mode");
}

/// Enter user mode using the platform's user segment selectors.
///
/// # Safety
/// The caller must have installed the task's address space and user stack.
#[inline]
pub unsafe fn enter_user(rip: u64, rsp: u64) -> ! {
    let sel = super::gdt::selectors();
    unsafe { super::context::enter_user(rip, rsp, sel.user_code.0 as u64, sel.user_data.0 as u64) }
}
