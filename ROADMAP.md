# K1K roadmap

Stage: 1.0.0-alpha.3

Stages go in order: `[x]` is done, `[ ]` is planned. The current stage is the first unfinished one.

## Boot and the base kernel
- [x] Boot via Limine (BIOS and UEFI), logging to COM1 and the framebuffer
- [x] GDT/TSS, IDT; an exception in ring 3 kills only the offending task
- [x] Physical and virtual memory, separate address spaces, kernel heap
- [x] ACPI, Local APIC timer, routing through the I/O APIC
- [x] Preemptive scheduler (round-robin, 10 ms quantum)
- [x] SMP: per-CPU blocks via GS base and `swapgs`

## Capabilities and ring-3 drivers
- [x] Capability tables and synchronous IPC endpoints
- [x] Capability transfer in messages (rights ∩ mask)
- [x] Memory objects and DMA memory
- [x] Capabilities for PCI devices, interrupts (ISA and MSI-X) and I/O ports
- [x] PS/2 keyboard driver in ring 3
- [x] NVMe driver in ring 3 with MSI-X interrupts

## Services from disk
- [x] Ring 3 via `syscall`/`sysret`, 22 syscalls
- [x] ELF64 loader and the `k1k-rt` runtime for Rust services
- [x] A supervisor restarts crashed services (with backoff)
- [x] Read-only FAT file server on top of NVMe
- [x] Services are loaded from `/SVC` on disk via `spawn`

## Files and service startup
- [x] File protocol (`open`/`read`/`stat`/`list` over a shared buffer) so
  services can read files themselves
- [x] Capabilities and launch arguments passed to spawned services, in
  manifest order, so a service finds its file server by name and not by slot
  number
- [x] A service manifest on disk instead of "everything in /SVC": only what
  `/SVC/MANIFEST.TXT` lists is started
- [x] A heap for every ring-3 task, with `k1k-rt` as its global allocator
  (host-tested against its own block list, `make test-heap`)
- [x] One allocator for the kernel and for services: the `k1k-alloc` crate,
  tested on the host with a fixed service heap and a growing kernel one

## Kernel: time, notifications, revocation
- [x] Asynchronous notifications: a `Notify` object is a counter of events with
  tasks waiting on it, so an event that arrives before the wait is not lost.
  `SIGNAL` and `WAIT` are separate rights; `irq_bind` can deliver an interrupt
  as a signal, which is what the ring-3 keyboard driver uses
- [x] IPIs: TLB shootdown (before an address space is freed, and after a change
  to the shared kernel half) and remote rescheduling (a woken task pulls an idle
  CPU out of `hlt` instead of waiting for the next tick)
- [x] HPET/TSC clocks: the TSC measured against the PIT and used only where the
  CPU says it is invariant, the HPET found in ACPI and on the PCI bus with its
  timers masked and its rate counted, and the tick counter as the fallback. The
  base is chosen at boot, the `time` syscall and `uptime_ms()` come from it, and
  every CPU's TSC reading is checked against every other. `make test-kvm` runs
  the autotest on the host's own TSC and HPET, which is the only place those
  paths can be trusted at all: TCG emulates neither
- [x] Capability revocation: a spawner is told which slot each of its grants
  landed in, `cap_revoke` takes it back, a revoked slot is a tombstone that is
  never reused, and tearing a task down strips its table. Withdrawing authority
  from another task needs `Control`, checked before the task is looked up
- [x] A scheduler without a single global lock: one run queue per CPU, work
  stealing with a bounded number of queues tried, per-CPU sleeper lists, and the
  task table kept for the slow paths only. A task is in exactly one place at a
  time and that is one compare-and-swap per move, so a task that would end up
  in two is caught at the transition that did it. Waking a task that is still
  on another CPU leaves it to that CPU, nothing that can wait for another CPU
  runs under a lock, and a task is never suspended inside a trap taken from
  ring 3 — a tick that arrives while a task is in user code waits for its next
  syscall
- [x] Returning the bootloader's memory to the PMM
- [x] A growing kernel heap: a 1 GiB window that starts unmapped and takes
  mebibytes from the PMM as they are needed, announcing the new pages to the
  other CPUs once interrupts are back on. The first 16 MiB of the window are
  mapped before the other CPUs start, because a page-table change is only
  visible after a TLB shootdown and the allocator cannot send one with
  interrupts off

- [x] Preempting ring-3 code at an arbitrary point (`ret_from_user`): `trap_dispatch` acts on deferred reschedules at trap return after EOI with `IF=0` across `swapgs; iretq` (safe across cross-CPU migration), proven by a zero-syscall ring-3 CPU-hog autotest (`sched] ring-3 preemption (ret_from_user): ok`) in both TCG and KVM

## K1OS on K1K
- [x] K1OS boots on K1K (boot test in CI on every push)
- [x] Service binaries delivered to `/SVC` as WARP packages: every service is a package for the platform `k1k-x86_64`, and `make disk` stages `/SVC` and `MANIFEST.TXT` with `warp --root … --platform k1k-x86_64 install` (WARP 0.4.12; WARP itself does not run on K1K yet, it needs a C library)
- [x] Server terminal and shell `sh` v9 on K1K: `kbd` sends keys to `sh`, which answers through `Console` (`console_write`); optional manifest capabilities (`?k1fs`, `?net`, `control`), dual-volume VFS `/` (FAT16) + `/k1fs` (K1FS), UTF-8 `ls` (`LIST2`), `SYS_TASK_LIST` (`ps`, `free`), `SYS_WAIT`/`SYS_KILL` + oneshot spawn (`run <path> [args...]`, `runbg <path> [args...]`, `kill <pid>`), `SYS_DMESG` (`dmesg`), command lists (`;`, `&&`, `||`) with exit status propagation (`$?`), `#` comments, `source <script>`, `test` / `[ ... ]`, `diff`, `basename`, `dirname`, pipelines (`|`), output redirection (`>` / `>>`), `grep` (`-i`/`-v`/`-c`), `tail`, `sort` (`-r`), `uniq` (`-c`), `tee` (`-a`), `find`, `cut`, `tr`, `sha256`, `which`, `true`/`false`, `seq`, `sleep`, `hostname`, `echo $VAR`, `df` (`STATFS`), `ifconfig` (`netproto::INFO`), `ss` (`netproto::SOCKS`), `env`/`export`, `hexdump`, `warp` package/pending status, `resolve`, `head`, `wc`, `cd pwd cat write touch mkdir rm rmdir mv cp stat date uname clear uptime mem ver help`; tested by typing through QEMU (`make test-shell`)
- [x] Wall-clock time (CMOS RTC → `SYS_CLOCK_REALTIME`, `libc time()`, `date` in `sh`) and hardware entropy (`RDRAND` with CPUID check and SplitMix64 fallback → `SYS_GETRANDOM`, `k1kc_entropy`), verified in `make test` (`chello: rtc/rng: ok`)
- [x] A first C library for K1K (`libc/`): string/stdlib/stdio/ctype/errno/assert/time over a small Rust syscall layer (`user/libc-sys`), so ordinary C programs build for `k1k-x86_64` and run in ring 3 as services (`user/c/chello`, shipped as a WARP package; `make libc`, `make test-libc`)
- [x] POSIX layer in `libc/` (`open`/`read`/`write`/`lseek`/`close`/`stat`/`fstat` routed across `/` FAT16 and `/k1fs` K1FS, `opendir`/`readdir`/`rewinddir`/`closedir`, `getcwd`/`chdir`/`access`/`isatty`/`sleep`/`usleep`/`nanosleep`, `poll`, `strtok_r`/`strcasecmp`/`strdup`/`strndup`, heapsort `qsort`/`bsearch`, `getopt`, `gmtime_r`/`strftime`, `dirname`/`basename`, `strtol`/`strtoul`/`strtoll`/`strtoull`, `realpath`, `fseek`/`rewind`/`ferror`/`clearerr`/`ungetc`, `sscanf`/`vsscanf`, `fnmatch`, `argv`/`envp` from launch args, `getpid`, `posix_spawn`/`waitpid`/`kill`, `getenv`/`setenv`/`unsetenv`, `clock_gettime`/`gettimeofday`, `rmdir`, POSIX `socket`/`connect`/`bind`/`listen`/`accept`/`send`/`recv`/`sendto`/`recvfrom` + `inet_pton`/`inet_ntop` over `netproto`, and page-backed `mmap`/`munmap` + direct-page large `malloc`), verified by `chello: posix/env/clock: ok`, `chello: mmap/large-malloc: ok`, `chello: getpid: ok`, `chello: proc-api: ok`, `chello: posix-dir-cwd: ok`, `chello: posix-v4: ok`, `chello: posix-v5: ok`, `netget: posix-socket: ok` and host unit tests (`make test-libc`)
- [ ] A fuller libc (musl is the candidate): full POSIX `fork()`/`execve()`, signals, pthreads and dynamic linking for unmodified third-party POSIX binaries
- [x] A network driver: `net`, a virtio-net service in ring 3 (modern virtio over PCI capabilities, new syscall `dev_config`); resolves the gateway with ARP and pings it in `make test`
- [x] DHCP client in `net`: leases the address, router and DNS server (checked in `make test`)
- [x] `net` is a small stack of its own (Ethernet, ARP, IPv4, ICMP echo, UDP with checksums) and a DNS stub resolver; it stays up and answers ARP and ping. DNS is logged but not required by `make test` (CI may have no upstream resolver)
- [x] TCP client in `net` (one connection, in-order receive, retransmitting send) and a socket-like IPC protocol (`netproto`); the `nettest` service fetches a file over HTTP from the host in `make test`; non-blocking `recv` (syscall 5, `nonblock`)
- [x] Server networking `net` v2: non-blocking event reactor, multi-socket TCP pool (`MAX_SOCKS=8`), passive TCP open (`LISTEN`/`ACCEPT`/`SOCK_SEND`/`SOCK_RECV`/`SOCK_CLOSE` in `netproto`) concurrent with outbound clients (`netget`, `warpcheck`); ring-3 HTTP server `k1srv` on `:8080` (`/status`, `/k1fs`, `/metrics` JSON with live `netproto::INFO`/`SOCKS` and `fsproto::STATFS` telemetry, `/dmesg` from the 32 KiB IRQ-safe kernel `klog` ring buffer via `SYS_DMESG = 35`) verified from the host via QEMU `hostfwd` (`k1srv-probe.sh`) in `make test`
- [x] Network stack `net` v3: virtio-net MSI-X interrupts (`dev_irq` + `Notify` with polling fallback), longest-prefix-match IPv4 routing table, bounded IPv4 fragment reassembly, and UDP sockets over IPC (`UDP_BIND`/`UDP_SENDTO`/`UDP_RECVFROM`/`UDP_CLOSE`, `UdpPool` up to 8 sockets) with UDP responder on `k1srv:8081` verified from the host via QEMU `hostfwd` in `make test`
- [x] TLS on K1K: BearSSL (vendored in `third_party/bearssl`, MIT) built freestanding against the C library; `netget` fetches a file over HTTP and over HTTPS (TLS 1.2, ECDHE-ECDSA-AES256-GCM) from the host in `make test`, pinning the server's public key
- [x] The part of libcurl that WARP uses, natively (`libc/curl`, header `curl/curl.h`): easy interface with URL, write/progress callbacks, headers, POST, HEAD, redirects, timeouts, HTTP and HTTPS over `net` and BearSSL, and `RESOLVE` (DNS by IPC) in `netproto`; `make test` runs GET, HTTPS, HEAD, a 404 with `FAILONERROR`, a redirect and a progress callback. It is not libcurl itself: that would need most of POSIX
- [x] Writable compatibility volume, first safe slice: FAT16 creates a new root-level 8.3 file over `fs → blk → NVMe` IPC; the FAT chain and payload are written before the directory entry publishes, and `make test` remounts the image after QEMU to check the write. Not a general POSIX API and not a WARP store
- [x] FAT16 compatibility API: subdirectories, controlled replace, unlink and rename with the crash semantics spelled out in `user/svc/fs/src/fat.rs` — private FAT state and payload land before the directory entry publishes (create/mkdir), replace repoints the entry in one sector write and releases the old chain afterwards, and unlink marks the name deleted before freeing the chain, so a power failure can leak clusters but never leave a dangling entry. IPC opcodes `MKDIR`/`CREATE` (with the `CREATE_REPLACE` flag)/`UNLINK`/`RENAME`, client `FileClient::{mkdir,create,unlink,rename}`; rename stays within one directory and there is no rmdir. Covered by the `make test-fat` host regression (on a scratch image, so it does not trip the guest) and by the `fatwrite` service in QEMU with a remount after exit. C adapter: `k1kc_mkdir/create/unlink/rename` in `user/libc-sys`, with `mkdir`/`unlink`/`rename` in the C library on top (errno with EEXIST/ENOTDIR/ENOSPC), all exercised by chello in `make test`; creating a file with its content is the K1K-specific `k1kc_create`, as the service has no open-for-write. Next: either data migration or moving WARP to K1FS
- [x] K1FS plain (slices 1–7): native crash-safe file system for K1OS (A/B
  superblocks, CoW metadata, CRC32, extents, UTF-8 directories, NVMe/blkproto
  FLUSH barrier, atomic cross-directory rename, rmdir, live post-commit block
  reclamation, power-cut regression at every write) and a dedicated ring-3
  `k1fs` service over a second NVMe (`blk1`) with `blkproto::INFO`, UTF-8
  `fsproto::LIST2` and `RMDIR`; verified end-to-end by `k1fscheck` and
  post-QEMU `mkfs-k1fs verify` in `make test` (design: [docs/K1FS.ru.md](docs/K1FS.ru.md))
- [x] K1FS slice 8: WARP store layout (`/warp/{store,staging,active,prev}`) and atomic cross-directory package activation/rollback on native K1FS (52+16 `FaultDisk` power-cut checks, ring-3 `k1fscheck` + `mkfs-k1fs verify` persistence) plus dual-volume `/` + `/k1fs` VFS and `rmdir` in `user/libc-sys`/`libc`
- [x] K1FS-CRYPT slice 1 (opt-in): freestanding `user/svc/fs/src/k1fs_crypt.rs` (`BLAKE2b` RFC 7693, `Argon2id` RFC 9106, `ChaCha20-Poly1305` RFC 8439, 4 passphrase DEK slots, volatile key zeroization, `CryptDisk<D>` with per-block nonces/tags and no hidden volumes or recovery backdoors), verified against official RFC vectors + encrypted power-cut tests (`make test-k1fs`) and `mkfs-k1fs format-crypt`/`verify-crypt`
- [x] K1FS-CRYPT slice 2: ring-3 `user/svc/k1fs` transparent `K1CR` vs plain detection (`Plain`/`Locked`/`Unlocked` via `k1fs_volume.rs`), `fsproto` `CRYPT_STATUS`/`CRYPT_UNLOCK`/`CRYPT_LOCK` + `FileClient` wrappers, `SYS_GETRANDOM` entropy, volatile wipe of passphrase/DEK/open inline buffers, 72 MiB `k1fs` heap for Argon2id, host lifecycle tests (`make test-k1fs`) and end-to-end QEMU encrypted boot/unlock/commit/lock/verify (`make test-k1fs-crypt`)
- [ ] K1FS-CRYPT production enablement: independent cryptographic review, ML-KEM recovery slots, and interactive boot passphrase prompt in `sh`/init
- [x] WARP's own POSIX needs on K1K: writable K1FS (`/k1fs`), `stat`/`rename`/`unlink`/`rmdir`, process `spawn`/`wait`/`kill` (`SYS_SPAWN_DESC`/`SYS_WAIT`/`SYS_KILL`), wall-clock/monotonic `time`, `getenv`/`setenv`, `socket()` and page-backed `mmap`/`malloc`
- [x] WARP running natively on K1K itself (`user/c/warp` over `/k1fs/warp`): downloads signed `.warp` (`tar.gz`) packages over HTTP via `libc/curl`, verifies detached Ed25519 signature (Monocypher) and SHA-256 (BearSSL, refusing tampered archives), extracts via freestanding RFC 1951/1952 `inflate.h` + ustar `tar`, and performs atomic cross-directory install, upgrade and rollback on native K1FS (`make test` + `mkfs-k1fs verify-warp`)
- [ ] Optional third-party antivirus: ClamAV (clearly marked as not ours) as a WARP package, and later a `scan` service that `fs`/WARP ask before a binary runs, Defender-style; needs the full libc and sockets
- [x] `warp-init` step 1 (offline): `tools/warp-disk.sh` generates and Ed25519-signs `/SVC/SVC.IDX` (`SVC.SIG`, `PUBKEY.HEX`); ring-3 service `user/c/warpinit` verifies the signature, refuses a tampered index and re-hashes every `/SVC/*.ELF` (BearSSL SHA-256) at boot without blocking startup, verified in `make test`
- [x] `warp-init` step 2 (online): compares `/SVC` against remote signed `svc-index.json` (`Ed25519` + monotonic `index_version` / RFC3339 `expires` rollback protection, refusing older indexes), downloads & SHA-256-verifies updates into `/k1fs/warp/pending/` for next-boot activation with a persisted `boot-trial.txt` rollback guard for core services (`fs`, `blk`, `net`, `warpinit`), degrades gracefully offline (`make test` + `warpinit-test`)
- [ ] NVIDIA GPU driver as a ring-3 service on top of the GSP firmware (after the nova driver in Linux), delivered by WARP

## Scale
- [x] A ceiling worth the name: arrays sized for 512 logical processors (the
  largest x86 part available has 256 cores and 512 threads), 32-bit apic ids end
  to end, MADT entry type 9 parsed, and the id and interrupt command through the
  x2APIC MSRs when the CPU reports the feature. Verified at 4, 8 and 16
  processors under QEMU and on the host's own processor under KVM
- [ ] More than 255 logical processors actually starting: the bootloader's
  processor tables name processors with eight-bit ids, so the wake-up needs to
  be done by hand (write the 32-bit id, INIT, two SIPIs) and validated on a
  socket that has one
- [ ] Interrupts addressed to a processor past 255: I/O APIC redirects and
  MSI-X entries have eight bits for the destination, so those ids need either
  the compatibility path spelled out or a different delivery route
- [ ] Boot at that size: starting 511 processors one INIT/SIPI at a time takes
  minutes, a per-CPU 32 KiB double-fault stack is 16 MiB of address space, and
  every TLB shootdown waits on 512 acknowledgements

## Other architectures
K1K runs only on x86_64 today: all platform code (GDT/IDT, APIC, ACPI) is written for it.
- [x] An `arch/` layer separated from the common kernel code (`kernel/src/arch/mod.rs` facade over a private `#[cfg(target_arch = "x86_64")] mod x86_64` backend + `cpu.rs`; zero direct `arch::x86_64` references outside `kernel/src/arch/`)
- [ ] aarch64 in QEMU (`virt`): GIC interrupt controller, ARM timer, boot through Limine over UEFI
- [ ] CI on aarch64
- [ ] Apple Silicon: the AIC interrupt controller, boot through m1n1 and U-Boot
- [ ] RISC-V (riscv64) — once there is real hardware to test on

## Small known issues
Rough edges noticed along the way; none blocks the current work, all are worth closing.
- [x] `uptime_ns()` and microsecond ping RTT: `net` spin-yields for ICMP replies and reports `ping 10.0.2.2: reply, <N> bytes, <M> us` over `SYS_TIME` (`clock::now_ns()`), required in `make test`
- [x] `net` drives virtio-net with MSI-X interrupts (`dev_irq` + `Notify`, polling kept only as fallback)
- [x] `net` has a longest-prefix-match IPv4 routing table and bounded IPv4 fragment reassembly (legacy transitional virtio-net stays unsupported by design)
- [x] `net` serves up to 8 concurrent TCP sockets (`LISTEN`/`ACCEPT`) and up to 8 concurrent UDP sockets (`UDP_BIND`/`SENDTO`/`RECVFROM`/`CLOSE`) over IPC alongside outbound clients
- [x] Local host-side UDP DNS responder (`tools/fixture-server.py` on `:18793`, serving `k1k.test` / `fixture.k1k.test` → `10.0.2.2`) wired into `net` boot and `netproto::RESOLVE`; `net] dns: k1k.test is 10.0.2.2` is now required by `make test` without needing upstream DNS
- [x] `make test-kvm` is run in CI (`.github/workflows/ci.yml` runs `make test-kvm` and uploads `build/serial-kvm.log`)
- [x] WARP 0.4.14 is published for all 5 platforms (`linux-x86_64`, `linux-x86_64-static`, `linux-aarch64` via OrbStack, `macos-aarch64`, and Termux `android-aarch64`) in both GitHub Releases (`v0.4.14`) and the signed `k1os` WARP repository (`KEYTRON/K1OS@packages`, synced to GitHub/GitLab/Forgejo)
- [ ] The GitVerse raw index link of the `k1os` WARP repository has not been checked with the client
- [ ] Uncommitted `ci/runner/*` changes in K1OS belong to another project's runner and wait for the owner's decision
- [x] `k1kc_entropy` uses kernel `SYS_GETRANDOM` (hardware `RDRAND` when advertised by CPUID with explicit SplitMix64 fallback; `virtio-rng` remains an optional future addition)
- [x] TLS X.509 certificate chain validation in `libc/curl` (`CURLOPT_CAINFO` PEM files + `CURLOPT_CAINFO_BLOB`) using BearSSL `br_x509_minimal` and CMOS RTC wall-clock time (`netget: tls/x509-ca: ok`, `netget: tls/untrusted-ca: refused`); shipping a full public root CA bundle as a WARP package remains
- [x] The curl subset speaks HTTP/1.1 (`Host`, `Connection: close`), decodes `Transfer-Encoding: chunked` (`netget: http11/chunked: ok`, host unit tests) and honors `CURLOPT_CAINFO` / `CURLOPT_CAINFO_BLOB`
