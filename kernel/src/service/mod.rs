//! Services: ring-3 programs the kernel supervises. This is the
//! "self-healing" half of the design — a crashed service is torn down
//! (address space, stack, capabilities) and re-instantiated from its image.
//!
//! A few services are embedded in the kernel image (drivers and the file
//! system); everything else is loaded from disk by `fs` through `spawn`.

use crate::arch::VirtAddr;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::arch::{interrupts as irq, irq as irqobj, pci};
use crate::ipc::Endpoint;
use crate::klog;
use crate::loader;
use crate::mm::vmm::{
    AddressSpace, BOOT_INFO_LAYOUT, BOOT_INFO_MAGIC, BootInfo, Flags, MAX_BOOT_ARGS,
    USER_HEAP_BASE, USER_HEAP_PAGES, USER_INFO_BASE, USER_STACK_TOP,
};
use crate::notify::Notify;
use crate::obj::{Capability, DeviceObject, Object, PortRange, Rights};
use crate::sched::{self, UserEntry, task::Task};

const USER_STACK_PAGES: usize = 16;
const MAX_RESTARTS_BEFORE_BACKOFF: u32 = 3;
const MAX_SERVICES: usize = 64;

/// A capability handed to a service at start (and on every restart).
#[derive(Clone)]
pub struct Grant {
    pub object: Object,
    pub rights: Rights,
}

impl Grant {
    fn endpoint(ep: &Arc<Endpoint>, rights: Rights) -> Self {
        Self {
            object: Object::Endpoint(ep.clone()),
            rights,
        }
    }

    /// Keep an already-derived capability as a grant, so a service spawned at
    /// runtime restarts with the same slots in the same order.
    pub fn of(cap: Capability) -> Self {
        Self {
            object: cap.object,
            rights: cap.rights,
        }
    }
}

pub struct ServiceSpec {
    pub name: &'static str,
    pub image: &'static [u8],
    pub grants: Vec<Grant>,
    /// Loaded from disk at runtime rather than embedded in the kernel.
    pub dynamic: bool,
    /// Launch arguments handed to the service, kept so a restart sees the
    /// same ones. Copied into the task's boot info page.
    pub args: &'static [u8],
}

pub struct ServiceState {
    pub spec: ServiceSpec,
    pub task: Option<sched::task::TaskId>,
    pub restarts: u32,
    pub last_exit: Option<i64>,
    /// A oneshot service is never restarted by the supervisor, whatever its
    /// exit code: it ran once and that is the end of it. Set when the launch
    /// arguments contain `oneshot=1`.
    pub oneshot: bool,
}

pub static SERVICES: Mutex<Vec<ServiceState>> = Mutex::new(Vec::new());

macro_rules! image {
    ($name:literal) => {
        include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".elf"))
    };
}

static PING: &[u8] = image!("ping");
static PONG: &[u8] = image!("pong");
static KBD: &[u8] = image!("kbd");
static NOTIFY: &[u8] = image!("notify");
static REVOKE: &[u8] = image!("revoke");
static BLK: &[u8] = image!("blk");
static NET: &[u8] = image!("net");
static K1FS: &[u8] = image!("k1fs");
static FS: &[u8] = image!("fs");

pub fn register(spec: ServiceSpec) -> Option<usize> {
    let mut s = SERVICES.lock();
    if s.len() >= MAX_SERVICES {
        return None;
    }
    let oneshot = args_contain_oneshot(spec.args);
    s.push(ServiceState {
        spec,
        task: None,
        restarts: 0,
        last_exit: None,
        oneshot,
    });
    Some(s.len() - 1)
}

/// Whether the launch arguments ask for a oneshot service: a `oneshot=1` line.
fn args_contain_oneshot(args: &[u8]) -> bool {
    let Ok(text) = core::str::from_utf8(args) else {
        return false;
    };
    text.lines().any(|l| l.trim() == "oneshot=1")
}

/// Register the embedded services and wire their capabilities.
pub fn init_builtin() {
    let req = Endpoint::new();
    let rep = Endpoint::new();
    let blk_req = Endpoint::new();
    // Keys from the keyboard driver to whoever reads the terminal: `kbd` sends on
    // one half, `fs` holds the other and hands it to a service the manifest
    // names `tty` (the shell). A send never blocks, so keys typed before a shell
    // exists wait in the queue instead of stopping the driver.
    let (tty_rx, tty_tx) = Endpoint::new_pair();

    // Keyboard driver: slot 0 = ISA IRQ 1, slot 1 = the 8042 ports 0x60..0x64,
    // slot 2 = where decoded keys go.
    register(ServiceSpec {
        name: "kbd",
        image: KBD,
        grants: alloc::vec![
            Grant {
                object: Object::Irq(irqobj::isa(1)),
                rights: Rights::RECV,
            },
            Grant {
                object: Object::Port(PortRange { base: 0x60, len: 5 }),
                rights: Rights::MAP_READ,
            },
            Grant::endpoint(&tty_tx, Rights::SEND),
        ],
        dynamic: false,
        args: b"",
    });

    // Notification semantics: slot 0 may signal and wait, slot 1 may only wait,
    // and both are the same object. The service checks that the two rights are
    // really separate, which is the reason they are.
    let shared = Notify::new();
    register(ServiceSpec {
        name: "notify",
        image: NOTIFY,
        grants: alloc::vec![
            Grant {
                object: Object::Notify(shared.clone()),
                rights: Rights::SIGNAL.union(Rights::WAIT),
            },
            Grant {
                object: Object::Notify(shared),
                rights: Rights::WAIT,
            },
        ],
        dynamic: false,
        args: b"",
    });

    // Capability revocation: slot 0 is a notification to take back, which is
    // all the semantics need.
    register(ServiceSpec {
        name: "revoke",
        image: REVOKE,
        grants: alloc::vec![Grant {
            object: Object::Notify(Notify::new()),
            rights: Rights::SIGNAL.union(Rights::WAIT),
        }],
        dynamic: false,
        args: b"",
    });

    // Storage driver: slot 0 = the first NVMe controller, slot 1 = request queue.
    let mut blk_grants = Vec::new();
    if let Some(nvme) = pci::find(0x01, 0x08) {
        pci::enable(&nvme);
        blk_grants.push(Grant {
            object: Object::Device(Arc::new(DeviceObject { pci: nvme })),
            rights: Rights::MAP_READ.union(Rights::MAP_WRITE),
        });
        klog!(
            "superv",
            "nvme {:02x}:{:02x}.{} handed to service 'blk'",
            nvme.bus,
            nvme.slot,
            nvme.func
        );
    } else {
        klog!("superv", "no NVMe controller found; 'blk' will exit");
    }
    blk_grants.push(Grant::endpoint(&blk_req, Rights::RECV));
    register(ServiceSpec {
        name: "blk",
        image: BLK,
        grants: blk_grants,
        dynamic: false,
        args: b"",
    });

    // Network driver: slot 0 = the first virtio network device (modern, 1af4:1041).
    let net_req = Endpoint::new();
    let mut net_grants = Vec::new();
    if let Some(nic) = pci::find_id(0x1af4, 0x1041) {
        pci::enable(&nic);
        net_grants.push(Grant {
            object: Object::Device(Arc::new(DeviceObject { pci: nic })),
            rights: Rights::MAP_READ.union(Rights::MAP_WRITE),
        });
        klog!(
            "superv",
            "virtio-net {:02x}:{:02x}.{} handed to service 'net'",
            nic.bus,
            nic.slot,
            nic.func
        );
        net_grants.push(Grant::endpoint(&net_req, Rights::RECV));
        register(ServiceSpec {
            name: "net",
            image: NET,
            grants: net_grants,
            dynamic: false,
            args: b"",
        });
    } else {
        klog!("superv", "no virtio-net device found; no 'net' service");
    }

    // Optional second NVMe controller: drives the native K1FS data volume via a
    // dedicated ring-3 `blk1` instance and a `k1fs` service that holds ONLY the
    // block capability and its own request endpoint — zero kernel FS code.
    let (k1fs_serve, k1fs_call) = Endpoint::new_pair();
    let has_k1fs = if let Some(nvme1) = pci::find_nth(0x01, 0x08, 1) {
        pci::enable(&nvme1);
        let blk1_req = Endpoint::new();
        klog!(
            "superv",
            "nvme {:02x}:{:02x}.{} handed to service 'blk1' (K1FS volume)",
            nvme1.bus,
            nvme1.slot,
            nvme1.func
        );
        register(ServiceSpec {
            name: "blk1",
            image: BLK,
            grants: alloc::vec![
                Grant {
                    object: Object::Device(Arc::new(DeviceObject { pci: nvme1 })),
                    rights: Rights::MAP_READ.union(Rights::MAP_WRITE),
                },
                Grant::endpoint(&blk1_req, Rights::RECV),
            ],
            dynamic: false,
            args: b"",
        });
        register(ServiceSpec {
            name: "k1fs",
            image: K1FS,
            grants: alloc::vec![
                Grant::endpoint(&blk1_req, Rights::SEND),
                Grant::endpoint(&k1fs_serve, Rights::RECV),
            ],
            dynamic: false,
            args: b"",
        });
        true
    } else {
        klog!("superv", "no second NVMe controller; no 'k1fs' service");
        false
    };

    // File system + init: slot 0 = blk requests, slot 1 = spawn authority,
    // slot 2 = the file service's receiving half, slot 3 = the half it hands
    // out so a service can call the file service, slot 4 = the keys, slot 5 =
    // the console, slot 6 = net, slot 7 = k1fs (when a second NVMe is attached).
    //
    // The two halves are separate objects linked to each other, which is what
    // makes the handout work: `fs` may only receive, a client may only send, and
    // no rights have to be widened to pass authority along. `fs` is init, so the
    // manifest on disk decides which of its capabilities it may delegate.
    let (fs_serve, fs_call) = Endpoint::new_pair();
    let mut fs_grants = alloc::vec![
        Grant::endpoint(&blk_req, Rights::SEND),
        Grant {
            object: Object::Control,
            rights: Rights::SPAWN.union(Rights::GRANT),
        },
        Grant::endpoint(&fs_serve, Rights::RECV),
        Grant::endpoint(&fs_call, Rights::SEND.union(Rights::GRANT)),
        // Slot 4 = the keys, slot 5 = the console: the shell's terminal, if
        // the manifest says so.
        Grant::endpoint(&tty_rx, Rights::RECV.union(Rights::GRANT)),
        Grant {
            object: Object::Console,
            rights: Rights::MAP_WRITE.union(Rights::GRANT),
        },
        // Slot 6 = the network service's request endpoint, for `net` in a manifest.
        Grant::endpoint(&net_req, Rights::SEND.union(Rights::GRANT)),
    ];
    if has_k1fs {
        fs_grants.push(Grant::endpoint(
            &k1fs_call,
            Rights::SEND.union(Rights::GRANT),
        ));
    }
    register(ServiceSpec {
        name: "fs",
        image: FS,
        grants: fs_grants,
        dynamic: false,
        args: if has_k1fs { b"k1fs=1" } else { b"" },
    });

    register(ServiceSpec {
        name: "pong",
        image: PONG,
        grants: alloc::vec![
            Grant::endpoint(&req, Rights::RECV),
            Grant::endpoint(&rep, Rights::SEND),
        ],
        dynamic: false,
        args: b"",
    });
    register(ServiceSpec {
        name: "ping",
        image: PING,
        grants: alloc::vec![
            Grant::endpoint(&req, Rights::SEND),
            Grant::endpoint(&rep, Rights::RECV),
        ],
        dynamic: false,
        args: b"",
    });
}

/// Register a service from an ELF image obtained at runtime and start it.
/// The image, name, capabilities and arguments are kept for the lifetime of
/// the kernel so the supervisor can restart the service with exactly the same
/// authority it was given the first time.
pub fn spawn_from_image(
    name: &str,
    image: Vec<u8>,
    grants: Vec<Grant>,
    args: &[u8],
) -> Option<sched::task::TaskId> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_graphic()) {
        return None;
    }
    let name: &'static str = Box::leak(String::from(name).into_boxed_str());
    let image: &'static [u8] = Box::leak(image.into_boxed_slice());
    let args: &'static [u8] = Box::leak(args.to_vec().into_boxed_slice());
    let n_grants = grants.len();
    let idx = register(ServiceSpec {
        name,
        image,
        grants,
        dynamic: true,
        args,
    })?;
    let id = spawn(idx)?;
    klog!(
        "superv",
        "spawned '{}' from disk as task {} ({} KiB ELF, {} capability slot(s))",
        name,
        id,
        image.len() / 1024,
        n_grants
    );
    Some(id)
}

/// Build a fresh ring-3 task for service `idx` and make it runnable.
pub fn spawn(idx: usize) -> Option<sched::task::TaskId> {
    let (name, image, grants, args) = {
        let s = SERVICES.lock();
        let st = s.get(idx)?;
        let grants: Vec<Capability> = st
            .spec
            .grants
            .iter()
            .map(|g| Capability {
                object: g.object.clone(),
                rights: g.rights,
            })
            .collect();
        (st.spec.name, st.spec.image, grants, st.spec.args)
    };

    // The id is reserved up front: the boot info page carries it, and the page
    // has to be in place before any CPU can enter the new task.
    let id = sched::reserve_task_id();
    let mut asp = AddressSpace::new()?;
    let loaded = match loader::load(&mut asp, image) {
        Ok(l) => l,
        Err(e) => {
            klog!(
                "superv",
                "service '{}': cannot load ELF image: {:?}",
                name,
                e
            );
            return None;
        }
    };
    let stack_bottom = USER_STACK_TOP - (USER_STACK_PAGES as u64) * 4096;
    asp.map_user_range(
        VirtAddr::new(stack_bottom),
        USER_STACK_PAGES,
        Flags::WRITABLE | Flags::NO_EXECUTE,
    )
    .ok()?;

    // The service heap its runtime allocates from, and the page that tells it
    // where that heap is. Both belong to the address space, so a restart gets
    // a fresh, zeroed heap.
    // Argon2id default key slots require 64 MiB of working memory.
    let heap_pages = if name == "k1fs" {
        72 * 256
    } else {
        USER_HEAP_PAGES
    };
    asp.map_user_range(
        VirtAddr::new(USER_HEAP_BASE),
        heap_pages,
        Flags::WRITABLE | Flags::NO_EXECUTE,
    )
    .ok()?;
    asp.map_user_range(
        VirtAddr::new(USER_INFO_BASE),
        1,
        Flags::WRITABLE | Flags::NO_EXECUTE,
    )
    .ok()?;
    write_boot_info(&mut asp, id, name, args, heap_pages)?;

    let mut t: Box<Task> = Task::new_kernel(id, name, user_task_entry, 0);
    t.addr_space = Some(asp);
    t.user = Some(UserEntry {
        rip: loaded.entry,
        rsp: USER_STACK_TOP - 16,
    });
    t.service = Some(idx);
    for cap in grants {
        t.caps.insert(cap);
    }
    sched::publish_task(t, id);
    {
        let mut s = SERVICES.lock();
        s[idx].task = Some(id);
    }
    Some(id)
}

/// Fill a new task's [`USER_INFO_BASE`] page: heap and stack bounds plus the
/// arguments its spawner attached.
fn write_boot_info(
    asp: &mut AddressSpace,
    task: sched::task::TaskId,
    name: &str,
    args: &[u8],
    heap_pages: usize,
) -> Option<()> {
    let n = args.len().min(MAX_BOOT_ARGS);
    let head = core::mem::size_of::<BootInfo>();
    let mut page = [0u8; 4096];
    let info = BootInfo {
        magic: BOOT_INFO_MAGIC,
        layout: BOOT_INFO_LAYOUT,
        task_id: task,
        _pad: 0,
        heap_base: USER_HEAP_BASE,
        heap_size: (heap_pages * 4096) as u64,
        stack_top: USER_STACK_TOP,
        arg_len: n as u64,
    };
    page[..head].copy_from_slice(unsafe {
        core::slice::from_raw_parts(&info as *const BootInfo as *const u8, head)
    });
    page[head..head + n].copy_from_slice(&args[..n]);
    page[head + n] = 0;

    let va = VirtAddr::new(USER_INFO_BASE);
    asp.write_user(va, &page[..head + n + 1]);
    if asp.translate(va).is_none() {
        klog!("superv", "WARNING: no boot info page for '{}'", name);
        return None;
    }
    Some(())
}

extern "C" fn user_task_entry(_: u64) {
    let entry = sched::with_current(|t| t.user.expect("user task without entry"));
    unsafe { crate::arch::trap::enter_user(entry.rip, entry.rsp) }
}

pub fn start_all() {
    let n = SERVICES.lock().len();
    for i in 0..n {
        let (name, size) = {
            let s = SERVICES.lock();
            (s[i].spec.name, s[i].spec.image.len())
        };
        match spawn(i) {
            Some(id) => klog!(
                "superv",
                "started service '{}' as task {} ({} KiB ELF)",
                name,
                id,
                size / 1024
            ),
            None => klog!("superv", "failed to start service '{}'", name),
        }
    }
}

/// The supervisor thread: reaps dead tasks and restarts services that
/// crashed or failed. A clean `exit(0)` means the service is done.
pub extern "C" fn supervisor_main(_: u64) {
    klog!(
        "superv",
        "supervisor running as task {}",
        sched::current_id()
    );
    loop {
        while let Some((dead, taken)) = sched::take_dead() {
            let name = dead.name;
            let code = dead.exit_code.unwrap_or(0);
            let svc = dead.service;
            let id = dead.id;
            drop(dead);
            if taken > 0 {
                klog!(
                    "superv",
                    "task {} lost {} capability slot(s) on the way out",
                    id,
                    taken
                );
            }

            let Some(idx) = svc else {
                klog!("superv", "reaped kernel thread '{}' (exit {})", name, code);
                continue;
            };

            // A oneshot service is never restarted, whatever its exit code:
            // it ran once and that is the end of it.
            let oneshot = {
                let s = SERVICES.lock();
                s[idx].oneshot
            };
            if oneshot {
                let mut s = SERVICES.lock();
                s[idx].task = None;
                s[idx].last_exit = Some(code);
                klog!(
                    "superv",
                    "oneshot service '{}' finished (code {}), not restarting",
                    name,
                    code
                );
                continue;
            }

            if code == 0 {
                let mut s = SERVICES.lock();
                s[idx].task = None;
                s[idx].last_exit = Some(0);
                klog!(
                    "superv",
                    "service '{}' finished cleanly, not restarting",
                    name
                );
                continue;
            }

            let (restarts, delay_ms) = {
                let mut s = SERVICES.lock();
                let st = &mut s[idx];
                st.task = None;
                st.last_exit = Some(code);
                st.restarts += 1;
                let backoff = if st.restarts > MAX_RESTARTS_BEFORE_BACKOFF {
                    (200u64 * (st.restarts - MAX_RESTARTS_BEFORE_BACKOFF) as u64).min(3000)
                } else {
                    0
                };
                (st.restarts, backoff)
            };
            let reason = if code < 0 { "crashed" } else { "failed" };
            klog!(
                "superv",
                "service '{}' {} (code {}) -> restarting (restart #{}{})",
                name,
                reason,
                code,
                restarts,
                if delay_ms > 0 {
                    alloc::format!(", backoff {} ms", delay_ms)
                } else {
                    String::new()
                }
            );
            if delay_ms > 0 {
                sched::sleep_ms(delay_ms);
            }
            match spawn(idx) {
                Some(id) => klog!(
                    "superv",
                    "service '{}' back up as task {} at {} ms",
                    name,
                    id,
                    irq::uptime_ms()
                ),
                None => klog!("superv", "service '{}' failed to respawn", name),
            }
        }
        sched::sleep_ms(50);
    }
}

pub fn restarts_of(name: &str) -> u32 {
    SERVICES
        .lock()
        .iter()
        .find(|s| s.spec.name == name)
        .map(|s| s.restarts)
        .unwrap_or(0)
}

/// The task a named service is currently running as, if any.
pub fn task_of(name: &str) -> Option<sched::task::TaskId> {
    SERVICES
        .lock()
        .iter()
        .find(|s| s.spec.name == name)
        .and_then(|s| s.task)
}

pub fn dump() {
    let s = SERVICES.lock();
    for st in s.iter() {
        // A service's capability table is the sum of what it was given and what
        // it gave back. Revoked slots in particular are worth seeing: they are
        // never reused, so a table filling with them is a service that will run
        // out of numbers one day.
        let (live, revoked, free, ctl) = st
            .task
            .and_then(|t| {
                sched::with_task(t, |task| {
                    (
                        task.caps.live_slots(),
                        task.caps.revoked_slots(),
                        task.caps.free_slots(),
                        task.caps.has_control(),
                    )
                })
            })
            .unwrap_or((0, 0, 0, false));
        klog!(
            "superv",
            "  {:<8} task={:<4} caps={} live/{} free/{} revoked{}{} restarts={} last_exit={:?}{}",
            st.spec.name,
            st.task.map(|t| t as i64).unwrap_or(-1),
            live,
            free,
            revoked,
            if ctl { ", Control" } else { "" },
            if st.oneshot { ", oneshot" } else { "" },
            st.restarts,
            st.last_exit,
            if st.spec.dynamic { " (from disk)" } else { "" }
        );
    }
}
