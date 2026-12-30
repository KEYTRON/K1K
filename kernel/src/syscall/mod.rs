//! System call dispatcher and user-memory access helpers.

use crate::arch::{PhysAddr, VirtAddr};
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::arch::interrupts as irq;
use crate::arch::{rng, rtc};
use crate::ipc::{Endpoint, IpcError, Message};
use crate::mm::pmm::{FRAME_SIZE, phys_to_virt};
use crate::notify::{Notify, Wait};
use crate::obj::{Capability, MemoryObject, Object, Rights};
use crate::service::Grant;
use crate::{klog, sched};

pub const SYS_LOG: u64 = 0;
pub const SYS_EXIT: u64 = 1;
pub const SYS_YIELD: u64 = 2;
pub const SYS_SLEEP: u64 = 3;
pub const SYS_SEND: u64 = 4;
pub const SYS_RECV: u64 = 5;
pub const SYS_INFO: u64 = 6;
pub const SYS_SEND_CAP: u64 = 7;
pub const SYS_CAP_DROP: u64 = 8;
pub const SYS_MEM_CREATE: u64 = 9;
pub const SYS_MEM_MAP: u64 = 10;
pub const SYS_EP_CREATE: u64 = 11;
pub const SYS_MEM_CREATE_DMA: u64 = 12;
pub const SYS_MEM_PHYS: u64 = 13;
pub const SYS_DEV_INFO: u64 = 14;
pub const SYS_DEV_MAP: u64 = 15;
pub const SYS_SPAWN: u64 = 16;
pub const SYS_IRQ_BIND: u64 = 17;
pub const SYS_IRQ_ACK: u64 = 18;
pub const SYS_DEV_IRQ: u64 = 19;
pub const SYS_PORT_IN: u64 = 20;
pub const SYS_PORT_OUT: u64 = 21;
pub const SYS_SPAWN_DESC: u64 = 22;
pub const SYS_NOTIFY_CREATE: u64 = 23;
pub const SYS_NOTIFY_WAIT: u64 = 24;
pub const SYS_NOTIFY_SIGNAL: u64 = 25;
pub const SYS_TIME: u64 = 26;
pub const SYS_CAP_REVOKE: u64 = 27;
pub const SYS_CONSOLE_WRITE: u64 = 28;
pub const SYS_DEV_CONFIG: u64 = 29;
pub const SYS_CLOCK_REALTIME: u64 = 30;
pub const SYS_GETRANDOM: u64 = 31;
pub const SYS_TASK_LIST: u64 = 32;
pub const SYS_WAIT: u64 = 33;
pub const SYS_KILL: u64 = 34;
pub const SYS_DMESG: u64 = 35;

/// Bytes in one `SYS_TASK_LIST` record.
pub const TASK_INFO_BYTES: usize = 32;
/// Most records one call may ask for: 128 × 32 = 4096 bytes, which is what
/// `user_range_ok` allows in one go.
const MAX_TASK_ENTRIES: u64 = 128;

pub const EPERM: i64 = -1;
pub const EAGAIN: i64 = -2;
pub const EFAULT: i64 = -3;
pub const EINVAL: i64 = -4;
pub const ENOSYS: i64 = -5;
pub const ENOMEM: i64 = -6;

/// `recv` reports "no capability attached" in word 3 with this value.
pub const NO_CAP: u64 = u64::MAX;

const USER_TOP: u64 = 0x0000_8000_0000_0000;
const MAX_LOG: u64 = 4096;
const MAX_MEM_PAGES: u64 = 1024;
const MAX_DMA_PAGES: u64 = 64;
/// Capabilities a single `spawn` may hand to the new service.
const MAX_SPAWN_GRANTS: u64 = 8;

/// Layout of the `dev_info` buffer, in u64 words.
pub const DEV_INFO_WORDS: usize = 14;

fn user_range_ok(ptr: u64, len: u64) -> bool {
    len <= MAX_LOG && ptr.checked_add(len).is_some_and(|end| end <= USER_TOP)
}

/// Translate a user virtual address through the current task's page tables.
fn translate_user(va: u64) -> Option<u64> {
    sched::with_current(|t| {
        t.addr_space
            .as_ref()?
            .translate(VirtAddr::new(va))
            .map(|p| p.as_u64())
    })
}

fn copy_from_user(ptr: u64, len: u64) -> Result<Vec<u8>, i64> {
    if !user_range_ok(ptr, len) {
        return Err(EFAULT);
    }
    let mut out = Vec::with_capacity(len as usize);
    let mut va = ptr;
    let end = ptr + len;
    while va < end {
        let pa = translate_user(va).ok_or(EFAULT)?;
        let chunk = (FRAME_SIZE - (va % FRAME_SIZE)).min(end - va) as usize;
        let src = phys_to_virt(PhysAddr::new(pa)).as_ptr::<u8>();
        out.extend_from_slice(unsafe { core::slice::from_raw_parts(src, chunk) });
        va += chunk as u64;
    }
    Ok(out)
}

fn copy_to_user(ptr: u64, data: &[u8]) -> Result<(), i64> {
    if !user_range_ok(ptr, data.len() as u64) {
        return Err(EFAULT);
    }
    let mut off = 0usize;
    while off < data.len() {
        let va = ptr + off as u64;
        let pa = translate_user(va).ok_or(EFAULT)?;
        let chunk = (FRAME_SIZE - (va % FRAME_SIZE)) as usize;
        let chunk = chunk.min(data.len() - off);
        let dst = phys_to_virt(PhysAddr::new(pa)).as_mut_ptr::<u8>();
        unsafe { core::ptr::copy_nonoverlapping(data[off..].as_ptr(), dst, chunk) };
        off += chunk;
    }
    Ok(())
}

fn words_to_bytes(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn lookup_endpoint(slot: u64, rights: Rights) -> Option<Arc<Endpoint>> {
    sched::with_current(|t| t.caps.lookup(slot as u32, rights)?.endpoint().cloned())
}

fn insert_cap(cap: Capability) -> i64 {
    match sched::with_current(|t| t.caps.insert(cap)) {
        Some(slot) => slot as i64,
        None => ENOMEM,
    }
}

fn sys_log(ptr: u64, len: u64) -> i64 {
    match copy_from_user(ptr, len) {
        Ok(bytes) => {
            let name = sched::with_current(|t| t.name);
            let s = core::str::from_utf8(&bytes).unwrap_or("<invalid utf-8>");
            klog!(name, "{}", s);
            0
        }
        Err(e) => e,
    }
}

/// Put raw bytes on the console. Needs a `Console` capability with `MAP_WRITE`;
/// one call carries at most a page, so a task cannot hold the console locks for
/// long. Control characters (`\n`, `\r`, backspace) are the console's own.
fn sys_console_write(slot: u64, ptr: u64, len: u64) -> i64 {
    let allowed = sched::with_current(|t| {
        t.caps
            .lookup(slot as u32, Rights::MAP_WRITE)
            .is_some_and(|c| c.is_console())
    });
    if !allowed {
        return EPERM;
    }
    if len > 4096 {
        return EINVAL;
    }
    match copy_from_user(ptr, len) {
        Ok(bytes) => {
            crate::console::write_raw(&bytes);
            len as i64
        }
        Err(e) => e,
    }
}

fn deliver(ep: &Endpoint, msg: Message) -> i64 {
    match ep.send(msg) {
        Ok(()) => 0,
        Err(IpcError::QueueFull) => EAGAIN,
    }
}

fn sys_send(slot: u64, w0: u64, w1: u64, w2: u64) -> i64 {
    let Some(ep) = lookup_endpoint(slot, Rights::SEND) else {
        return EPERM;
    };
    deliver(&ep, Message::new(sched::current_id(), [w0, w1, w2, NO_CAP]))
}

/// Send `w0` plus a copy of capability `cap_slot` (rights ∩ `mask`) over `ep_slot`.
fn sys_send_cap(ep_slot: u64, cap_slot: u64, mask: u64, w0: u64) -> i64 {
    let Some(ep) = lookup_endpoint(ep_slot, Rights::SEND) else {
        return EPERM;
    };
    let Some(cap) = sched::with_current(|t| t.caps.derive(cap_slot as u32, Rights(mask as u32)))
    else {
        return EPERM;
    };
    let mut msg = Message::new(sched::current_id(), [w0, 0, 0, NO_CAP]);
    msg.cap = Some(cap);
    deliver(&ep, msg)
}

fn sys_recv(slot: u64, buf: u64, nonblock: u64) -> i64 {
    let Some(ep) = lookup_endpoint(slot, Rights::RECV) else {
        return EPERM;
    };
    if !user_range_ok(buf, 32) {
        return EFAULT;
    }
    let mut msg = if nonblock != 0 {
        match ep.try_recv() {
            Some(m) => m,
            None => return EAGAIN,
        }
    } else {
        ep.recv()
    };
    msg.words[3] = match msg.cap.take() {
        Some(cap) => sched::with_current(|t| t.caps.insert(cap))
            .map(|s| s as u64)
            .unwrap_or(NO_CAP),
        None => NO_CAP,
    };
    match copy_to_user(buf, &words_to_bytes(&msg.words)) {
        Ok(()) => msg.sender as i64,
        Err(e) => e,
    }
}

/// Take a capability slot out of a task's table, whoever is asking.
///
/// The slot is a tombstone afterwards: the number never names anything again.
/// The kernel uses this to strip a task it is about to release, and a task with
/// `Control` uses it to withdraw what it delegated.
pub fn revoke_cap(task: sched::task::TaskId, slot: u32) -> Result<(), i64> {
    match sched::with_task(task, |t| t.caps.revoke(slot)) {
        Some(Some(_)) => Ok(()),
        _ => Err(EINVAL),
    }
}

/// Take every capability out of a task's table, which is what tearing a task down
/// has to mean: a task that is being released must not still be able to reach
/// anything, however briefly it is still around to be asked.
pub fn revoke_all(task: sched::task::TaskId) -> usize {
    let mut n = 0;
    while n <= 4096 {
        let stepped = sched::with_task(task, |t| {
            match (0..t.caps.slot_count()).find(|s| t.caps.get(*s as u32).is_some()) {
                Some(s) => t.caps.revoke(s as u32).is_some(),
                None => false,
            }
        });
        match stepped {
            Some(true) => n += 1,
            _ => break,
        }
    }
    n
}

/// A task may always revoke its own. Anything else needs the same authority that
/// spawns services: the kernel has no parentage, only capability tables, so
/// `Control` is what says "you may take authority back out of other tasks".
///
/// The authority is checked before the task is looked up, so the answer does not
/// tell an unprivileged task which tasks exist.
fn sys_cap_revoke(task: u64, slot: u64) -> i64 {
    let me = sched::current_id();
    let victim = task as u32;
    if victim != me && !sched::with_current(|t| t.caps.has_control()) {
        return EPERM;
    }
    match revoke_cap(victim, slot as u32) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

fn sys_cap_drop(slot: u64) -> i64 {
    match sched::with_current(|t| t.caps.remove(slot as u32)) {
        Some(_) => 0,
        None => EINVAL,
    }
}

fn sys_ep_create() -> i64 {
    insert_cap(Capability {
        object: Object::Endpoint(Endpoint::new()),
        rights: Rights::SEND.union(Rights::RECV).union(Rights::GRANT),
    })
}

fn sys_mem_create(pages: u64, dma: bool) -> i64 {
    let limit = if dma { MAX_DMA_PAGES } else { MAX_MEM_PAGES };
    if pages == 0 || pages > limit {
        return EINVAL;
    }
    let obj = if dma {
        MemoryObject::new_contiguous(pages as usize)
    } else {
        MemoryObject::new(pages as usize)
    };
    let Some(obj) = obj else {
        return ENOMEM;
    };
    let mut rights = Rights::MAP_READ
        .union(Rights::MAP_WRITE)
        .union(Rights::GRANT);
    if dma {
        rights = rights.union(Rights::DMA);
    }
    insert_cap(Capability {
        object: Object::Memory(obj),
        rights,
    })
}

fn sys_mem_map(slot: u64, writable: u64) -> i64 {
    let writable = writable != 0;
    let need = if writable {
        Rights::MAP_READ.union(Rights::MAP_WRITE)
    } else {
        Rights::MAP_READ
    };
    let Some(obj) = sched::with_current(|t| t.caps.lookup(slot as u32, need)?.memory().cloned())
    else {
        return EPERM;
    };
    let mapped = sched::with_current(|t| t.addr_space.as_mut()?.map_shared(obj, writable));
    match mapped {
        Some(va) => va.as_u64() as i64,
        None => ENOMEM,
    }
}

/// Physical address of a contiguous memory object (DMA right required).
fn sys_mem_phys(slot: u64) -> i64 {
    let Some(obj) =
        sched::with_current(|t| t.caps.lookup(slot as u32, Rights::DMA)?.memory().cloned())
    else {
        return EPERM;
    };
    if !obj.is_contiguous() {
        return EINVAL;
    }
    obj.frames()[0].start_address().as_u64() as i64
}

/// Describe a device: word 0 = vendor | device<<16 | class<<32 | subclass<<40,
/// word 1 = bus<<16 | slot<<8 | func, then 6 × (base, size | io<<63).
fn sys_dev_info(slot: u64, buf: u64) -> i64 {
    let Some(dev) = sched::with_current(|t| {
        t.caps
            .lookup(slot as u32, Rights::MAP_READ)?
            .device()
            .cloned()
    }) else {
        return EPERM;
    };
    let p = &dev.pci;
    let mut words = [0u64; DEV_INFO_WORDS];
    words[0] = p.vendor as u64
        | (p.device as u64) << 16
        | (p.class as u64) << 32
        | (p.subclass as u64) << 40;
    words[1] = (p.bus as u64) << 16 | (p.slot as u64) << 8 | p.func as u64;
    for (i, b) in p.bars.iter().enumerate() {
        words[2 + 2 * i] = b.base;
        words[3 + 2 * i] = b.size | if b.io { 1 << 63 } else { 0 };
    }
    match copy_to_user(buf, &words_to_bytes(&words)) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Copy the first 256 bytes of a device's PCI configuration space to the caller.
fn sys_dev_config(slot: u64, buf: u64) -> i64 {
    let Some(dev) = sched::with_current(|t| {
        t.caps
            .lookup(slot as u32, Rights::MAP_READ)?
            .device()
            .cloned()
    }) else {
        return EPERM;
    };
    let words = crate::arch::pci::config_space(&dev.pci);
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    match copy_to_user(buf, &bytes) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Map a device's memory BAR into the caller's address space.
fn sys_dev_map(slot: u64, bar: u64) -> i64 {
    let need = Rights::MAP_READ.union(Rights::MAP_WRITE);
    let Some(dev) = sched::with_current(|t| t.caps.lookup(slot as u32, need)?.device().cloned())
    else {
        return EPERM;
    };
    let Some(b) = dev.pci.bars.get(bar as usize).copied() else {
        return EINVAL;
    };
    if b.size == 0 || b.io {
        return EINVAL;
    }
    let mapped = sched::with_current(|t| {
        t.addr_space
            .as_mut()?
            .map_device(PhysAddr::new(b.base), b.size)
    });
    match mapped {
        Some(va) => va.as_u64() as i64,
        None => ENOMEM,
    }
}

/// Create a supervised service from an ELF image held in a memory object.
/// Needs a `Control` capability with `SPAWN` in `ctl_slot`.
fn sys_spawn(ctl_slot: u64, mem_slot: u64, size: u64, name: u64) -> i64 {
    // Name: pointer in the low 48 bits, length in the top 16.
    let (name_ptr, name_len) = (name & 0xFFFF_FFFF_FFFF, name >> 48);
    let Ok(name_bytes) = copy_from_user(name_ptr, name_len.min(32)) else {
        return EFAULT;
    };
    let Ok(name) = core::str::from_utf8(&name_bytes) else {
        return EINVAL;
    };
    match start_service(ctl_slot, mem_slot, size, name, &[], &[]) {
        Ok(Some(id)) => id as i64,
        Ok(None) => EINVAL,
        Err(e) => e,
    }
}

/// [`SYS_SPAWN_DESC`]: everything [`sys_spawn`] does plus the capabilities and
/// launch arguments the new service starts with. The descriptor lives in the
/// caller's address space:
///
/// ```text
/// word 0  ctl_slot   1  mem_slot    2  size       3  name_ptr
/// word 4  name_len   5  n_grants    6  arg_ptr    7  arg_len
/// then n_grants × { slot, rights }
/// ```
///
/// Each grant is derived from the caller's own table, so it can never carry
/// more authority than the spawner holds (and needs `GRANT` to pass it on).
/// The new task's capabilities are numbered in the order given, starting at
/// slot 0, which is what the `caps=` launch argument reports to the service.
fn sys_spawn_desc(desc: u64, receipt: u64) -> i64 {
    const WORDS: usize = 8;
    let Ok(head) = copy_from_user(desc, (WORDS * 8) as u64) else {
        return EFAULT;
    };
    let word = |i: usize| -> u64 {
        let mut b = [0u8; 8];
        b.copy_from_slice(&head[i * 8..i * 8 + 8]);
        u64::from_le_bytes(b)
    };
    let (ctl_slot, mem_slot, size) = (word(0), word(1), word(2));
    let (name_ptr, name_len) = (word(3), word(4));
    let n_grants = word(5);
    let (arg_ptr, arg_len) = (word(6), word(7));

    if n_grants > MAX_SPAWN_GRANTS || arg_len as usize > crate::mm::vmm::MAX_BOOT_ARGS {
        return EINVAL;
    }
    let Ok(name_bytes) = copy_from_user(name_ptr, name_len.min(32)) else {
        return EFAULT;
    };
    let Ok(name) = core::str::from_utf8(&name_bytes) else {
        return EINVAL;
    };
    let mut grants = Vec::new();
    if n_grants > 0 {
        let table = desc + (WORDS * 8) as u64;
        let Ok(raw) = copy_from_user(table, n_grants * 16) else {
            return EFAULT;
        };
        for i in 0..n_grants as usize {
            let mut s = [0u8; 8];
            let mut r = [0u8; 8];
            s.copy_from_slice(&raw[i * 16..i * 16 + 8]);
            r.copy_from_slice(&raw[i * 16 + 8..i * 16 + 16]);
            let slot = u64::from_le_bytes(s) as u32;
            let rights = Rights(u32::from_le_bytes([r[0], r[1], r[2], r[3]]));
            // Spawn already requires `Control` with `SPAWN` — the highest
            // authority in the system — so the `GRANT` right that `derive`
            // demands for IPC delegation is not asked again here: a spawner
            // delegates what it holds, reduced to the requested rights, and
            // the authority check above is what gates who may spawn at all.
            // This is what lets a shell that holds `fs`/`console` (without
            // `GRANT`) start a program and hand those same capabilities on.
            let Some(cap) = sched::with_current(|t| {
                t.caps.get(slot).map(|c| {
                    Grant::of(Capability {
                        object: c.object.clone(),
                        rights: c.rights.intersect(rights),
                    })
                })
            }) else {
                return EPERM;
            };
            grants.push(cap);
        }
    }
    let args = if arg_len == 0 {
        Vec::new()
    } else {
        match copy_from_user(arg_ptr, arg_len) {
            Ok(a) => a,
            Err(e) => return e,
        }
    };
    let started = match start_service(ctl_slot, mem_slot, size, name, &grants, &args) {
        Ok(Some(id)) => id,
        Ok(None) => return EINVAL,
        Err(e) => return e,
    };
    // Hand back the slot numbers the new task's capabilities ended up in, so
    // that the grantor can address them later — which is the difference between
    // delegating authority and being able to withdraw it.
    if receipt != 0 && !write_receipt(receipt, started, grants.len()) {
        return EFAULT;
    }
    started as i64
}

/// Tell the spawner which slots its grants ended up in.
fn write_receipt(ptr: u64, task: u32, grants: usize) -> bool {
    let mut words = [0u64; MAX_SPAWN_GRANTS as usize + 1];
    words[0] = task as u64;
    for (i, w) in words[1..=grants].iter_mut().enumerate() {
        *w = sched::with_task(task, |t| {
            // The grants are inserted in order into a fresh table, so the slots
            // are consecutive from the first free one; asking the table is the
            // only way to be sure of it.
            t.caps.slot_at(i).map(|s| s as u64)
        })
        .flatten()
        .unwrap_or(u64::MAX);
    }
    copy_to_user(ptr, &words_to_bytes(&words)).is_ok()
}

/// Validate the spawn authority, copy the image out of the caller's memory
/// object and hand both to the supervisor.
fn start_service(
    ctl_slot: u64,
    mem_slot: u64,
    size: u64,
    name: &str,
    grants: &[Grant],
    args: &[u8],
) -> Result<Option<sched::task::TaskId>, i64> {
    let allowed = sched::with_current(|t| {
        t.caps
            .lookup(ctl_slot as u32, Rights::SPAWN)
            .is_some_and(|c| c.is_control())
    });
    if !allowed {
        return Err(EPERM);
    }
    let Some(obj) = sched::with_current(|t| {
        t.caps
            .lookup(mem_slot as u32, Rights::MAP_READ)?
            .memory()
            .cloned()
    }) else {
        return Err(EPERM);
    };
    let size = size as usize;
    if size == 0 || size > obj.pages() * FRAME_SIZE as usize {
        return Err(EINVAL);
    }
    let mut image = Vec::with_capacity(size);
    for frame in obj.frames() {
        let take = (size - image.len()).min(FRAME_SIZE as usize);
        if take == 0 {
            break;
        }
        let src = phys_to_virt(frame.start_address()).as_ptr::<u8>();
        image.extend_from_slice(unsafe { core::slice::from_raw_parts(src, take) });
    }
    Ok(crate::service::spawn_from_image(
        name,
        image,
        grants.to_vec(),
        args,
    ))
}

/// Deliver an interrupt object's events to `ep_slot` (needs RECV on the irq).
/// Bind an interrupt to whatever the driver wants to receive it on.
///
/// An endpoint gets a message per interrupt, which is what a driver that has to
/// know *which* interrupt it was needs. A notification gets a signal, which is
/// what a driver that only has to drain the device wants: nothing is allocated
/// on the interrupt path and an interrupt that arrives before the driver is
/// waiting is not lost.
fn sys_irq_bind(irq_slot: u64, target_slot: u64) -> i64 {
    let Some(irq_obj) =
        sched::with_current(|t| t.caps.lookup(irq_slot as u32, Rights::RECV)?.irq().cloned())
    else {
        return EPERM;
    };
    enum Target {
        Endpoint(Arc<Endpoint>),
        Notify(Arc<Notify>),
    }
    let target = sched::with_current(|t| {
        let cap = t.caps.get(target_slot as u32)?;
        match &cap.object {
            Object::Endpoint(ep) if cap.rights.contains(Rights::SEND) => {
                Some(Target::Endpoint(ep.clone()))
            }
            // Receiving a signal is the driver's side of the deal; signalling it
            // is the kernel's, so `WAIT` is all that is asked for.
            Object::Notify(n) if cap.rights.contains(Rights::WAIT) => {
                Some(Target::Notify(n.clone()))
            }
            _ => None,
        }
    });
    let Some(target) = target else {
        return EPERM;
    };
    match target {
        Target::Endpoint(ep) => irq_obj.bind(ep),
        Target::Notify(n) => irq_obj.bind_notify(n),
    }
    0
}

/// A notification the caller owns: it can signal it, wait on it and hand it on.
fn sys_notify_create() -> i64 {
    insert_cap(Capability {
        object: Object::Notify(Notify::new()),
        rights: Rights::SIGNAL.union(Rights::WAIT).union(Rights::GRANT),
    })
}

/// `mode` is 0 for one signal (blocking), 1 for one signal without blocking,
/// 2 for every pending signal. Returns how many signals were taken.
fn sys_notify_wait(slot: u64, mode: u64) -> i64 {
    let mode = match mode {
        0 => Wait::One,
        1 => Wait::Poll,
        2 => Wait::All,
        _ => return EINVAL,
    };
    let Some(notify) =
        sched::with_current(|t| t.caps.lookup(slot as u32, Rights::WAIT)?.notify().cloned())
    else {
        return EPERM;
    };
    match notify.wait(mode) {
        Some(taken) => taken as i64,
        None => EAGAIN,
    }
}

/// Record `count` signals. Returns how many waiting tasks were woken.
fn sys_notify_signal(slot: u64, count: u64) -> i64 {
    let Some(notify) = sched::with_current(|t| {
        t.caps
            .lookup(slot as u32, Rights::SIGNAL)?
            .notify()
            .cloned()
    }) else {
        return EPERM;
    };
    if count == 0 {
        return EINVAL;
    }
    notify.signal(count.min(u32::MAX as u64) as u32) as i64
}

fn sys_irq_ack(irq_slot: u64) -> i64 {
    let Some(irq_obj) =
        sched::with_current(|t| t.caps.lookup(irq_slot as u32, Rights::RECV)?.irq().cloned())
    else {
        return EPERM;
    };
    irq_obj.ack();
    0
}

/// Give the caller an interrupt object for a device it holds (MSI-X entry 0).
fn sys_dev_irq(dev_slot: u64) -> i64 {
    let need = Rights::MAP_READ.union(Rights::MAP_WRITE);
    let Some(dev) =
        sched::with_current(|t| t.caps.lookup(dev_slot as u32, need)?.device().cloned())
    else {
        return EPERM;
    };
    let Some(obj) = crate::arch::irq::msix(&dev.pci) else {
        return EINVAL;
    };
    insert_cap(Capability {
        object: Object::Irq(obj),
        rights: Rights::RECV.union(Rights::GRANT),
    })
}

fn port_access(slot: u64, offset: u64, width: u64) -> Result<u16, i64> {
    let Some(range) = sched::with_current(|t| t.caps.lookup(slot as u32, Rights::MAP_READ)?.port())
    else {
        return Err(EPERM);
    };
    if !matches!(width, 1 | 2 | 4) || offset + width > range.len as u64 {
        return Err(EINVAL);
    }
    Ok(range.base + offset as u16)
}

fn sys_port_in(slot: u64, offset: u64, width: u64) -> i64 {
    let port = match port_access(slot, offset, width) {
        Ok(p) => p,
        Err(e) => return e,
    };
    unsafe { crate::arch::port_in(port, width) }.unwrap_or_else(|e| e)
}

fn sys_port_out(slot: u64, offset: u64, width: u64, value: u64) -> i64 {
    let port = match port_access(slot, offset, width) {
        Ok(p) => p,
        Err(e) => return e,
    };
    unsafe { crate::arch::port_out(port, width, value) }.map_or_else(|e| e, |()| 0)
}

fn sys_info(buf: u64) -> i64 {
    let words = [irq::uptime_ms(), sched::current_id() as u64];
    match copy_to_user(buf, &words_to_bytes(&words)) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// Copy up to `cap` packed task records into the caller's buffer and return
/// how many were written.
///
/// One record is 32 bytes: `[0..4]` id (u32), `[4]` state, `[5]` flags
/// (bit 0 = ring 3), `[6..8]` cpu (u16, 0xFFFF if none), `[8..32]` name
/// (NUL-padded UTF-8).
fn sys_task_list(buf: u64, cap: u64) -> i64 {
    if cap == 0 || cap > MAX_TASK_ENTRIES {
        return EINVAL;
    }
    let snapshots = sched::task_snapshots();
    let n = snapshots.len().min(cap as usize);
    let mut out = Vec::with_capacity(n * TASK_INFO_BYTES);
    for s in snapshots.iter().take(n) {
        out.extend_from_slice(&s.id.to_le_bytes());
        out.push(s.state);
        out.push(if s.is_user { 1 } else { 0 });
        let cpu = if s.cpu >= 0xFFFF {
            0xFFFFu16
        } else {
            s.cpu as u16
        };
        out.extend_from_slice(&cpu.to_le_bytes());
        let name = s.name.as_bytes();
        let take = name.len().min(24);
        let mut field = [0u8; 24];
        field[..take].copy_from_slice(&name[..take]);
        out.extend_from_slice(&field);
    }
    match copy_to_user(buf, &out) {
        Ok(()) => n as i64,
        Err(e) => e,
    }
}

fn sys_getrandom(ptr: u64, len: u64) -> i64 {
    if len > 4096 {
        return EINVAL;
    }
    if !user_range_ok(ptr, len) {
        return EFAULT;
    }
    let mut bytes = Vec::with_capacity(len as usize);
    bytes.resize(len as usize, 0);
    rng::fill_bytes(&mut bytes);
    match copy_to_user(ptr, &bytes) {
        Ok(()) => len as i64,
        Err(e) => e,
    }
}

/// Snapshot the log before touching any user memory, then copy it out in
/// chunks accepted by the existing user-memory helper.
#[inline(never)]
fn sys_dmesg(ptr: u64, len: u64) -> i64 {
    if len == 0 {
        return 0;
    }
    if len > crate::klog::CAPACITY as u64 {
        return EINVAL;
    }
    if !ptr.checked_add(len).is_some_and(|end| end <= USER_TOP) {
        return EFAULT;
    }
    let mut snapshot = [0u8; crate::klog::CAPACITY];
    let count = crate::klog::read_tail(&mut snapshot[..len as usize]);
    for (i, chunk) in snapshot[..count].chunks(MAX_LOG as usize).enumerate() {
        if let Err(e) = copy_to_user(ptr + i as u64 * MAX_LOG, chunk) {
            return e;
        }
    }
    count as i64
}

/// Wait for a task to finish and collect its exit code.
///
/// `flags & 1` is `WNOHANG`: return `EAGAIN` at once when the task is still
/// running. When `out_code_ptr` is non-null the exit code is written there as
/// a little-endian `i64`. Returns the task id on success, `EINVAL` when no
/// such task ever existed, `EFAULT` on a bad pointer.
///
/// The sleep-recheck loop takes no lock across `sleep_ms`: every check is a
/// fresh lookup under the table lock or the exit-ring lock, so a waiter can
/// never deadlock the scheduler or the task it is waiting for.
fn sys_wait(task_id: u64, flags: u64, out_code_ptr: u64) -> i64 {
    let id = task_id as u32;
    if id == 0 {
        return EINVAL;
    }
    if out_code_ptr != 0 && !user_range_ok(out_code_ptr, 8) {
        return EFAULT;
    }
    let nohang = flags & 1 != 0;
    loop {
        if let Some(code) = sched::try_exit_code(id) {
            if out_code_ptr != 0 {
                if let Err(e) = copy_to_user(out_code_ptr, &code.to_le_bytes()) {
                    return e;
                }
            }
            return id as i64;
        }
        if !sched::is_alive(id) {
            return EINVAL;
        }
        if nohang {
            return EAGAIN;
        }
        sched::sleep_ms(5);
    }
}

/// Terminate a user task. The caller must hold a `Control` capability with
/// `SPAWN` in `ctl_slot` — the same authority that spawns services and revokes
/// other tasks' capabilities. The authority is checked before the target is
/// looked up, so the answer does not tell an unprivileged task which tasks
/// exist. Kernel tasks, idle tasks and the caller itself are refused.
fn sys_kill(ctl_slot: u64, task_id: u64, exit_code: u64) -> i64 {
    let allowed = sched::with_current(|t| {
        t.caps
            .lookup(ctl_slot as u32, Rights::SPAWN)
            .is_some_and(|c| c.is_control())
    });
    if !allowed {
        return EPERM;
    }
    match sched::kill_user_task(task_id as u32, exit_code as i64) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn dispatch(nr: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    // A tick or a reschedule request that arrived while this task was in user
    // code is normally acted on at the trap return path (`ret_from_user` in
    // `trap_dispatch`). This check is the fallback for a request that arrived
    // between the last trap exit and this syscall entry. Acting on it here
    // costs nothing when nothing is waiting: the flag is only set when the
    // quantum ran out or somebody asked this CPU to look at its run queue.
    if sched::take_deferred_resched() {
        sched::yield_now();
    }
    // A task killed while it was running user code notices here, before its
    // syscall is handled.
    sched::exit_if_killed();
    let ret = match nr {
        SYS_LOG => sys_log(a0, a1),
        SYS_EXIT => sched::exit_current(a0 as i64),
        SYS_YIELD => {
            sched::yield_now();
            0
        }
        SYS_SLEEP => {
            sched::sleep_ms(a0.min(60_000));
            0
        }
        SYS_SEND => sys_send(a0, a1, a2, a3),
        SYS_RECV => sys_recv(a0, a1, a2),
        SYS_INFO => sys_info(a0),
        SYS_SEND_CAP => sys_send_cap(a0, a1, a2, a3),
        SYS_CAP_DROP => sys_cap_drop(a0),
        SYS_MEM_CREATE => sys_mem_create(a0, false),
        SYS_MEM_MAP => sys_mem_map(a0, a1),
        SYS_EP_CREATE => sys_ep_create(),
        SYS_MEM_CREATE_DMA => sys_mem_create(a0, true),
        SYS_MEM_PHYS => sys_mem_phys(a0),
        SYS_DEV_INFO => sys_dev_info(a0, a1),
        SYS_DEV_MAP => sys_dev_map(a0, a1),
        SYS_SPAWN => sys_spawn(a0, a1, a2, a3),
        SYS_CAP_REVOKE => sys_cap_revoke(a0, a1),
        SYS_CONSOLE_WRITE => sys_console_write(a0, a1, a2),
        SYS_DEV_CONFIG => sys_dev_config(a0, a1),
        SYS_TIME => {
            // The monotonic clock: what the tick counter cannot answer, since it
            // only advances in whole interrupts and only on the boot processor.
            irq::uptime_ns() as i64
        }
        SYS_NOTIFY_CREATE => sys_notify_create(),
        SYS_NOTIFY_WAIT => sys_notify_wait(a0, a1),
        SYS_NOTIFY_SIGNAL => sys_notify_signal(a0, a1),
        SYS_SPAWN_DESC => sys_spawn_desc(a0, a1),
        SYS_IRQ_BIND => sys_irq_bind(a0, a1),
        SYS_IRQ_ACK => sys_irq_ack(a0),
        SYS_DEV_IRQ => sys_dev_irq(a0),
        SYS_PORT_IN => sys_port_in(a0, a1, a2),
        SYS_PORT_OUT => sys_port_out(a0, a1, a2, a3),
        SYS_CLOCK_REALTIME => rtc::now_secs() as i64,
        SYS_GETRANDOM => sys_getrandom(a0, a1),
        SYS_TASK_LIST => sys_task_list(a0, a1),
        SYS_WAIT => sys_wait(a0, a1, a2),
        SYS_KILL => sys_kill(a0, a1, a2),
        SYS_DMESG => sys_dmesg(a0, a1),
        _ => {
            let name = sched::with_current(|t| t.name);
            klog!("sys", "task '{}' invoked unknown syscall {}", name, nr);
            ENOSYS
        }
    };
    // A task killed while blocked inside this syscall (e.g. in `recv`) notices
    // here, before the return to user mode.
    sched::exit_if_killed();
    ret
}
