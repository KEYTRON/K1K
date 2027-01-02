MAKEFLAGS += -rR
.SUFFIXES:

PROFILE   ?= dev
# `+invtsc` and `+rdtscp` are what the emulated TSC actually does — a fixed rate
# and the same reading on every core — but the default CPU model does not
# advertise them, and the kernel only trusts a clock the CPU vouches for. The
# fallback (counting timer interrupts) is the one worth not testing by default.
# `+rdrand` also exercises the hardware entropy path; omitting it tests the
# explicit TSC+RTC fallback without changing the kernel.
QEMUFLAGS ?= -m 512M -smp 4 -cpu qemu64,+invtsc,+rdtscp,+rdrand
LIMINE     = third_party/limine
BUILD      = build
ISO        = $(BUILD)/k1k.iso
TEST_ISO   = $(BUILD)/k1k-test.iso
TEST_CONF  = $(BUILD)/limine-test.conf
DISK       = $(BUILD)/disk.img
K1FS_DISK  = $(BUILD)/k1fs.img
K1K_VERSION = $(shell sed -n 's/^version *= *"\(.*\)"/\1/p' kernel/Cargo.toml | head -1 | tr - .)
export WARP_SRC WARP
export WARP_NO_P2P=1
DISK_MB   ?= 16
K1FS_MB   ?= 8
K1SRV_PORT ?= 18080
K1SRV_UDP_PORT ?= 18081

# Storage the ring-3 blk services drive: NVMe 0 holds the FAT16 /SVC boot
# volume, NVMe 1 holds the native crash-safe K1FS volume driven by blk1 + k1fs.
QEMU_NET   = -netdev user,id=net0,hostfwd=tcp:127.0.0.1:$(K1SRV_PORT)-:8080,hostfwd=udp:127.0.0.1:$(K1SRV_UDP_PORT)-:8081 \
             -device virtio-net-pci,netdev=net0,disable-legacy=on
QEMU_DISK  = -drive file=$(DISK),if=none,format=raw,id=nvme0 \
             -device nvme,drive=nvme0,serial=K1K-NVME-0001
QEMU_K1FS  = -drive file=$(K1FS_DISK),if=none,format=raw,id=nvme1 \
             -device nvme,drive=nvme1,serial=K1K-K1FS-0001

ifeq ($(PROFILE),release)
  CARGO_PROFILE_FLAG = --release
  KERNEL_ELF = kernel/target/x86_64-unknown-none/release/k1k
else
  CARGO_PROFILE_FLAG =
  KERNEL_ELF = kernel/target/x86_64-unknown-none/debug/k1k
endif

.PHONY: libc bearssl test-libc test-fat test-k1fs test-k1fs-crypt all user kernel iso test-iso disk k1fs-disk run run-bios run-uefi test test-shell test-heap clean distclean limine fmt clippy

all: iso

$(LIMINE)/limine:
	@test -d $(LIMINE) || git clone --depth=1 --branch v9.x-binary https://github.com/limine-bootloader/limine.git $(LIMINE)
	$(MAKE) -s -C $(LIMINE)

limine: $(LIMINE)/limine

# Ring-3 services live in their own workspace; kernel/build.rs builds them
# automatically, this target is for working on them in isolation.
user:
	cd user && cargo build --release --workspace --target-dir $(USER_TARGET)

kernel:
	cd kernel && cargo build $(CARGO_PROFILE_FLAG)

iso: $(LIMINE)/limine kernel
	sh tools/mkiso.sh $(KERNEL_ELF) limine.conf $(ISO)

$(TEST_CONF): limine.conf
	@mkdir -p $(BUILD)
	sed 's/^\(\s*\)kaslr: no/\1kaslr: no\n\1cmdline: autotest/' limine.conf > $(TEST_CONF)

test-iso: $(LIMINE)/limine kernel $(TEST_CONF)
	sh tools/mkiso.sh $(KERNEL_ELF) $(TEST_CONF) $(TEST_ISO)

# Where the user workspace builds; override (with K1K_USER_TARGET_DIR for the
# kernel's build.rs) when the source tree is read-only.
USER_TARGET ?= $(CURDIR)/user/target
export K1K_USER_TARGET_DIR = $(USER_TARGET)
USER_BIN = $(USER_TARGET)/x86_64-unknown-none/release

# The C library (libc/): plain C on top of the Rust syscall layer in
# user/libc-sys, and the C programs built with it (user/c/*). Freestanding:
# no red zone and no SSE in ring 3, and -fno-builtin so the string functions are
# not turned into calls to themselves.
CC_K1K     = gcc
CFLAGS_K1K = -O2 -Wall -Wextra -ffreestanding -fno-builtin -fno-tree-loop-distribute-patterns \
             -fno-stack-protector -fno-pic -fno-pie -mno-red-zone -mgeneral-regs-only \
             -nostdinc -isystem libc/include -isystem $(shell $(CC_K1K) -print-file-name=include)
LIBC_OBJ   = $(patsubst libc/src/%.c,$(BUILD)/libc/%.o,$(wildcard libc/src/*.c))
LIBC_SYS   = $(USER_BIN)/libk1kc_sys.a
C_PROGRAMS = chello netget warpcheck warpinit warp

# WARP's Ed25519 verifier is deliberately linked only into the services that
# verify signatures (warpcheck, warpinit). The implementation is consumed from
# the WARP checkout which already stages the disk, so K1K does not grow a
# second, drifting crypto copy.
WARP_SRC := $(if $(strip $(WARP_SRC)),$(WARP_SRC),$(abspath $(CURDIR)/../WARP))
WARP_VENDOR = $(WARP_SRC)/src/vendor
WARP_CRYPTO = $(BUILD)/warp/monocypher.o $(BUILD)/warp/monocypher-ed25519.o

$(BUILD)/libc/%.o: libc/src/%.c $(shell find libc/include libc/src -name '*.h')
	@mkdir -p $(BUILD)/libc
	$(CC_K1K) $(CFLAGS_K1K) -c $< -o $@

$(BUILD)/libc/libk1kc.a: $(LIBC_OBJ)
	ar rcs $@ $(LIBC_OBJ)

$(LIBC_SYS): user
	@test -f $@

$(BUILD)/c/%: user/c/%/*.c $(BUILD)/libc/libk1kc.a $(LIBC_SYS) $(BUILD)/bearssl/libbearssl.a $(BUILD)/libc/libk1kcurl.a
	@mkdir -p $(BUILD)/c
	$(CC_K1K) $(CFLAGS_K1K) -Ithird_party/bearssl/inc $(CFLAGS_EXTRA) -c user/c/$*/*.c -o $(BUILD)/c/$*.o
	$(CC_K1K) -nostdlib -static -no-pie -Wl,-T,user/user.ld -Wl,-zmax-page-size=0x1000 -Wl,--gc-sections \
		-o $@ $(BUILD)/c/$*.o $(EXTRA_OBJ) $(BUILD)/libc/libk1kcurl.a $(BUILD)/bearssl/libbearssl.a $(LIBC_SYS) $(BUILD)/libc/libk1kc.a $(LIBC_SYS) $(BUILD)/libc/libk1kc.a

$(BUILD)/c/warpcheck: CFLAGS_EXTRA = -I$(WARP_VENDOR)
$(BUILD)/c/warpcheck: EXTRA_OBJ = $(WARP_CRYPTO)
$(BUILD)/c/warpcheck: $(WARP_CRYPTO)

$(BUILD)/c/warpinit: CFLAGS_EXTRA = -I$(WARP_VENDOR)
$(BUILD)/c/warpinit: EXTRA_OBJ = $(WARP_CRYPTO)
$(BUILD)/c/warpinit: $(WARP_CRYPTO)

$(BUILD)/c/warp: CFLAGS_EXTRA = -I$(WARP_VENDOR)
$(BUILD)/c/warp: EXTRA_OBJ = $(WARP_CRYPTO)
$(BUILD)/c/warp: $(WARP_CRYPTO)

$(BUILD)/warp/monocypher.o: $(WARP_VENDOR)/monocypher.c $(WARP_VENDOR)/monocypher.h
	@mkdir -p $(dir $@)
	$(CC_K1K) $(CFLAGS_K1K) -I$(WARP_VENDOR) -c $< -o $@

$(BUILD)/warp/monocypher-ed25519.o: $(WARP_VENDOR)/monocypher-ed25519.c $(WARP_VENDOR)/monocypher-ed25519.h $(WARP_VENDOR)/monocypher.h
	@mkdir -p $(dir $@)
	$(CC_K1K) $(CFLAGS_K1K) -I$(WARP_VENDOR) -c $< -o $@

# BearSSL (third_party/bearssl), vendored, for TLS. The system time and entropy
# sources and the SSE/AES-NI paths do not exist in ring 3 on K1K, so they are
# switched off; the program seeds the engine itself.
BEARSSL_FLAGS = -Ithird_party/bearssl/inc -Ithird_party/bearssl/src -DBR_USE_UNIX_TIME=0 \
                -DBR_USE_WIN32_TIME=0 -DBR_USE_GETENTROPY=0 -DBR_USE_URANDOM=0 -DBR_USE_WIN32_RAND=0 \
                -DBR_RDRAND=0 -DBR_AES_X86NI=0 -DBR_SSE2=0 -DBR_POWER8=0
BEARSSL_SRC   = $(shell find third_party/bearssl/src -name '*.c')
BEARSSL_OBJ   = $(patsubst third_party/bearssl/src/%.c,$(BUILD)/bearssl/%.o,$(BEARSSL_SRC))

$(BUILD)/bearssl/%.o: third_party/bearssl/src/%.c
	@mkdir -p $(dir $@)
	@$(CC_K1K) $(CFLAGS_K1K) -w $(BEARSSL_FLAGS) -c $< -o $@

$(BUILD)/bearssl/libbearssl.a: $(BEARSSL_OBJ)
	@ar rcs $@ $(BEARSSL_OBJ)

bearssl: $(BUILD)/bearssl/libbearssl.a

# The curl subset (libc/curl, headers in libc/include/curl): needs BearSSL.
$(BUILD)/libc/curl.o: libc/curl/curl.c $(wildcard libc/include/curl/*.h)
	@mkdir -p $(BUILD)/libc
	$(CC_K1K) $(CFLAGS_K1K) -Ithird_party/bearssl/inc -c $< -o $@

$(BUILD)/libc/libk1kcurl.a: $(BUILD)/libc/curl.o
	@ar rcs $@ $<

libc: $(addprefix $(BUILD)/c/,$(C_PROGRAMS))

# The formatter behind printf against the host's C library, case by case.
test-libc:
	@mkdir -p $(BUILD)/libc
	cc -O1 -Wall -Wno-format -o $(BUILD)/libc/format-test libc/tests/format-test.c libc/src/format.c
	$(BUILD)/libc/format-test
	cc -O1 -Wall -idirafter libc/include -o $(BUILD)/libc/posix-curl-test libc/tests/posix-curl-test.c libc/src/env.c libc/src/chunked.c
	$(BUILD)/libc/posix-curl-test
	cc -O1 -Wall -Iuser/c/warp -o $(BUILD)/libc/warp-inflate-test libc/tests/warp-inflate-test.c
	python3 -c 'import io, tarfile; t=tarfile.open("$(BUILD)/libc/test.tar.gz","w:gz"); [ (ti:=tarfile.TarInfo(n), setattr(ti,"size",len(d)), t.addfile(ti, io.BytesIO(d))) for n,d in [("manifest.json",b"{}"),("files/hello.txt",b"k1k-inflate-ok\n")] ]; t.close()'
	$(BUILD)/libc/warp-inflate-test $(BUILD)/libc/test.tar.gz "k1k-inflate-ok"
	cc -O1 -Wall -Wextra -idirafter libc/include -Iuser/c/warpinit -o $(BUILD)/libc/warpinit-test libc/tests/warpinit-test.c
	$(BUILD)/libc/warpinit-test
	cc -O1 -Wall -Wextra -idirafter libc/include -o $(BUILD)/libc/socket-mmap-test libc/tests/socket-mmap-test.c
	$(BUILD)/libc/socket-mmap-test
	cc -O1 -Wall -Wextra -idirafter libc/include -o $(BUILD)/libc/argv-test libc/tests/argv-test.c
	$(BUILD)/libc/argv-test
	cc -O1 -Wall -Wextra -idirafter libc/include -o $(BUILD)/libc/proc-test libc/tests/proc-test.c
	$(BUILD)/libc/proc-test
	cc -O1 -Wall -Wextra -idirafter libc/include -o $(BUILD)/libc/posix-v3-test libc/tests/posix-v3-test.c
	$(BUILD)/libc/posix-v3-test
	cc -O1 -Wall -Wextra -idirafter libc/include -o $(BUILD)/libc/posix-v4-test libc/tests/posix-v4-test.c
	$(BUILD)/libc/posix-v4-test
	cc -O1 -Wall -Wextra -o $(BUILD)/libc/posix-v5-test libc/tests/posix-v5-test.c
	$(BUILD)/libc/posix-v5-test

# FAT disk image: /SVC holds the service images and the manifest that says
# which of them to start, with what capabilities. WARP stages /SVC: each service is
# a package for the platform k1k-x86_64 (tools/warp-disk.sh; needs WARP 0.4.12+,
# $(WARP_SRC) or a built $(WARP), mtools, python3).
# name:image:capabilities — the manifest fs reads at boot. Only what is listed
# here is started; an image dropped into /SVC without a manifest line stays
# inert. A capability of "-" means none.
DISK_SERVICES = \
	hello:HELLO.ELF:fs \
	flaky:FLAKY.EOF:- \
	sh:SH.ELF:fs,?k1fs,?net,tty,console,control \
	chello:CHELLO.ELF:fs,console \
	k1srv:K1SRV.ELF:net,?k1fs,console \
	netget:NETGET.ELF:console,net \
	warpcheck:WARPCHK.ELF:console,net \
	warpinit:WARPINIT.ELF:fs,?k1fs,?net,console \
	warp:WARP.ELF:?k1fs,net,console \
	fatwrite:FATWRITE.ELF:fs,console \
	k1fscheck:K1FSCHK.ELF:k1fs,console

$(DISK): user libc
	@mkdir -p $(BUILD)
	dd if=/dev/zero of=$(DISK) bs=1M count=$(DISK_MB) status=none
	mformat -i $(DISK) -v K1KDISK ::
	mmd -i $(DISK) ::/SVC
	printf 'K1K disk image v1 - FAT volume served by fs over blk\n' > $(BUILD)/README.TXT
	mcopy -i $(DISK) $(BUILD)/README.TXT ::/README.TXT
	sh tools/warp-disk.sh $(DISK) $(USER_BIN) $(K1K_VERSION) $(DISK_SERVICES)
	mdir -i $(DISK) ::/SVC

disk: $(DISK)

# This uses the exact FAT implementation compiled into fs, but runs against
# a scratch copy of the newly produced image on the host: the QEMU boot test
# later uses the original image, so the regression must not leave its own
# files (WARP.TST, DIR1) behind for the guest to trip over. It exercises
# FAT16 allocation, both FAT mirrors, zeroing, free/remount, the
# compatibility API and the end-of-directory handling before QEMU sees the
# image.
FAT_TEST = $(BUILD)/fat16-test
$(FAT_TEST): tools/fat16-test.rs user/svc/fs/src/fat.rs
	@mkdir -p $(BUILD)
	rustc --edition=2024 -O $< -o $@

test-fat: $(DISK) $(FAT_TEST)
	cp $(DISK) $(BUILD)/fat-test.img
	$(FAT_TEST) $(BUILD)/fat-test.img

# K1FS slice 1 (superblock format, mkfs, A/B mount) against a scratch image.
# Like test-fat, this never touches $(DISK): the FAT compatibility volume
# the guest boots from stays byte-identical.
K1FS_TEST = $(BUILD)/k1fs-test
$(K1FS_TEST): tools/k1fs-test.rs user/svc/fs/src/k1fs_volume.rs user/rt/src/fsproto.rs user/svc/fs/src/k1fs.rs user/svc/fs/src/k1fs_crypt.rs user/svc/fs/src/fat.rs
	@mkdir -p $(BUILD)
	rustc --edition=2024 -O -C debug-assertions=yes $< -o $@

test-k1fs: $(K1FS_TEST)
	dd if=/dev/zero of=$(BUILD)/k1fs-test.img bs=1M count=4 status=none
	$(K1FS_TEST) $(BUILD)/k1fs-test.img

MKFS_K1FS = $(BUILD)/mkfs-k1fs
$(MKFS_K1FS): tools/mkfs-k1fs.rs user/svc/fs/src/k1fs.rs user/svc/fs/src/k1fs_crypt.rs user/svc/fs/src/fat.rs
	@mkdir -p $(BUILD)
	rustc --edition=2024 -O $< -o $@

# Dedicated encrypted guest test; the ordinary disk and manifest stay intact.
test-k1fs-crypt: iso $(DISK) $(MKFS_K1FS)
	cp $(DISK) $(BUILD)/crypt-fat.img
	printf 'k1fscryptcheck K1FSCHK.ELF k1fs,console\n' > $(BUILD)/crypt-manifest.txt
	mcopy -o -i $(BUILD)/crypt-fat.img $(BUILD)/crypt-manifest.txt ::/SVC/MANIFEST.TXT
	dd if=/dev/zero of=$(BUILD)/crypt-test.img bs=1M count=$(K1FS_MB) status=none
	$(MKFS_K1FS) format-crypt $(BUILD)/crypt-test.img k1fs-test-passphrase
	@rm -f $(BUILD)/crypt-serial.log
	@qemu-system-x86_64 -M q35 -cdrom $(ISO) -boot d -display none -no-reboot \
		-serial file:$(BUILD)/crypt-serial.log \
		$(subst $(DISK),$(BUILD)/crypt-fat.img,$(QEMU_DISK)) \
		$(subst $(K1FS_DISK),$(BUILD)/crypt-test.img,$(QEMU_K1FS)) \
		$(QEMUFLAGS) & pid=$$!; \
	trap 'kill $$pid 2>/dev/null || true; wait $$pid 2>/dev/null || true' EXIT; \
	timeout 180 sh -c 'while kill -0 "$$1" 2>/dev/null; do \
		grep -qs "k1fscheck: encrypted lifecycle: ok" "$$2" && exit 0; \
		grep -qs "k1fscheck: FAIL" "$$2" && exit 1; sleep 1; done; exit 1' \
		sh $$pid $(BUILD)/crypt-serial.log; status=$$?; cat $(BUILD)/crypt-serial.log; exit $$status
	$(MKFS_K1FS) verify-crypt $(BUILD)/crypt-test.img k1fs-test-passphrase

$(K1FS_DISK): $(MKFS_K1FS)
	@mkdir -p $(BUILD)
	dd if=/dev/zero of=$(K1FS_DISK) bs=1M count=$(K1FS_MB) status=none
	$(MKFS_K1FS) format $(K1FS_DISK)

k1fs-disk: $(K1FS_DISK)

run: run-bios

run-bios: iso $(DISK) $(K1FS_DISK)
	qemu-system-x86_64 -M q35 -cdrom $(ISO) -boot d -serial stdio $(QEMU_DISK) $(QEMU_K1FS) $(QEMU_NET) $(QEMUFLAGS)

run-uefi: iso $(DISK) $(K1FS_DISK)
	qemu-system-x86_64 -M q35 \
		-drive if=pflash,unit=0,format=raw,file=/usr/share/edk2-ovmf/OVMF_CODE.fd,readonly=on \
		-cdrom $(ISO) -serial stdio $(QEMU_DISK) $(QEMU_K1FS) $(QEMU_NET) $(QEMUFLAGS)

# Headless self-test: kernel boots with `autotest`, runs the services for a
# few seconds and exits QEMU with status 33 (success) via isa-debug-exit.
# The serial log must show fs mounting the disk, starting the manifest and
# serving a real file read to a service that got no memory address of its own.
test: test-iso $(DISK) $(K1FS_DISK) test-fat test-k1fs
	@rm -f $(BUILD)/serial.log
	@sh tools/http-fixture.sh start $(BUILD)
	@sh tools/k1srv-probe.sh start $(BUILD) $(K1SRV_PORT) $(K1SRV_UDP_PORT)
	@timeout 90 qemu-system-x86_64 -M q35 -cdrom $(TEST_ISO) -boot d \
		-display none -serial file:$(BUILD)/serial.log -no-reboot \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04 $(QEMU_DISK) $(QEMU_K1FS) $(QEMU_NET) $(QEMUFLAGS); \
	status=$$?; sh tools/http-fixture.sh stop $(BUILD); sh tools/k1srv-probe.sh stop $(BUILD); cat $(BUILD)/serial.log; echo "qemu exit: $$status"; \
	test $$status -eq 33 \
		&& grep -q 'fs\] mounted' $(BUILD)/serial.log \
		&& grep -q 'blk flush: ok' $(BUILD)/serial.log \
		&& grep -q 'k1fs\] mounted K1FS' $(BUILD)/serial.log \
		&& grep -q 'k1fscheck: utf8/list2: ok' $(BUILD)/serial.log \
		&& grep -q 'k1fscheck: cross-dir activate/rmdir: ok' $(BUILD)/serial.log \
		&& grep -q 'k1fscheck: warp store activate/rollback: ok' $(BUILD)/serial.log \
		&& grep -q 'notify\] notification semantics ok' $(BUILD)/serial.log \
		&& grep -q 'revoke\] capability revocation ok' $(BUILD)/serial.log \
		&& grep -q 'superv\] task [0-9]* lost [0-9]* capability slot' $(BUILD)/serial.log \
		&& grep -q 'cap\] withdrew' $(BUILD)/serial.log \
		&& grep -qE 'sched\] ring-3 preemption \(ret_from_user\): ok \([1-9][0-9]* preempts\)' $(BUILD)/serial.log \
		&& grep -q 'kbd\] keyboard driver online (ring 3, IRQ 1 via notification)' $(BUILD)/serial.log \
		&& grep -q 'sh\] shell online' $(BUILD)/serial.log \
		&& grep -q 'chello: /README.TXT says "K1K disk image' $(BUILD)/serial.log \
		&& grep -q 'net\] ping 10.0.2.2: reply' $(BUILD)/serial.log \
		&& grep -qE 'net\] ping 10\.0\.2\.2: reply, [0-9]+ bytes, [0-9]+ us' $(BUILD)/serial.log \
		&& grep -q 'net\] dns: k1k.test is 10.0.2.2' $(BUILD)/serial.log \
		&& grep -q 'net\] dhcp: leased 10.0.2.15' $(BUILD)/serial.log \
		&& grep -q 'net\] virtio-net MSI-X bound' $(BUILD)/serial.log \
		&& grep -q 'net\] route/reassembly self-test: ok' $(BUILD)/serial.log \
		&& grep -q 'netget: http ok' $(BUILD)/serial.log \
		&& grep -q 'netget: https ok' $(BUILD)/serial.log \
		&& grep -q 'netget: curl: ok' $(BUILD)/serial.log \
		&& grep -q 'netget: http11/chunked: ok' $(BUILD)/serial.log \
		&& grep -q 'netget: tls/x509-ca: ok' $(BUILD)/serial.log \
		&& grep -q 'netget: tls/untrusted-ca: refused' $(BUILD)/serial.log \
		&& grep -q 'netget: posix-socket: ok' $(BUILD)/serial.log \
		&& grep -q 'k1srv\] k1srv: listening on tcp :8080' $(BUILD)/serial.log \
		&& grep -q 'k1srv\] k1srv: listening on udp :8081' $(BUILD)/serial.log \
		&& test -f $(BUILD)/k1srv-probe.ok \
		&& grep -q 'warpcheck: signed k1k-x86_64 index: ok' $(BUILD)/serial.log \
		&& grep -q 'warpcheck: tampered index: refused' $(BUILD)/serial.log \
		&& grep -q 'warp-init: signed /SVC/SVC.IDX: ok' $(BUILD)/serial.log \
		&& grep -q 'warp-init: tampered index: refused' $(BUILD)/serial.log \
		&& grep -qE 'warp-init: verified [0-9]+/[0-9]+ services \(0 mismatches\)' $(BUILD)/serial.log \
		&& grep -q 'warp-init: trial-boot rollback guard: ok' $(BUILD)/serial.log \
		&& grep -q 'warp-init: online signed svc-index.json: ok' $(BUILD)/serial.log \
		&& grep -q 'warp-init: rollback index: refused' $(BUILD)/serial.log \
		&& grep -q 'warp-init: staged update hello (v2) for next boot: ok' $(BUILD)/serial.log \
		&& grep -q 'warp: install k1k-pkg@1.0.0 on K1FS: ok' $(BUILD)/serial.log \
		&& grep -q 'warp: tampered archive: refused' $(BUILD)/serial.log \
		&& grep -q 'warp: upgrade k1k-pkg@2.0.0 on K1FS: ok' $(BUILD)/serial.log \
		&& grep -q 'warp: rollback/reactivate k1k-pkg: ok' $(BUILD)/serial.log \
		&& grep -q 'fatwrite: root create/read: ok' $(BUILD)/serial.log \
		&& grep -q 'fatwrite: mkdir/replace/rename/unlink: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: writes: ok' $(BUILD)/serial.log \
		&& grep -q 'rtc\] ' $(BUILD)/serial.log \
		&& grep -q 'chello: rtc/rng: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: posix/env/clock: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: mmap/large-malloc: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: getpid: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: proc-api: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: posix-dir-cwd: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: posix-v4: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: posix-v5: ok' $(BUILD)/serial.log \
		&& grep -q 'chello: done' $(BUILD)/serial.log \
		&& grep -q "started 'hello' from /SVC/HELLO.ELF" $(BUILD)/serial.log \
		&& grep -q "started 'flaky' from /SVC/FLAKY.EOF" $(BUILD)/serial.log \
		&& grep -q 'fs\] serving files' $(BUILD)/serial.log \
		&& grep -q 'hello\] /SVC holds' $(BUILD)/serial.log \
		&& grep -q 'hello\] /README.TXT:' $(BUILD)/serial.log \
		&& $(FAT_TEST) $(DISK) verify-write \
		&& $(MKFS_K1FS) verify $(K1FS_DISK) \
		&& $(MKFS_K1FS) verify-warp $(K1FS_DISK)

# The shell, typed to through the emulated keyboard: kbd (ring 3) decodes the
# keys and sends them to sh, which answers on the console. Needs socat.
test-shell: iso $(DISK) $(K1FS_DISK)
	@K1FS_DISK="$(K1FS_DISK)" sh tools/shell-test.sh $(ISO) $(DISK) $(QEMU_NET) $(QEMUFLAGS)

# The same autotest under KVM, where the machine is the host: the TSC is the
# host's own, and the HPET is the chipset's real one. Two things have to be asked
# for explicitly, because a filtered CPUID view hides both: `+invtsc` (the host
# kernel does not promise an invariant TSC to its guests, whatever the hardware
# does) and `+rdtscp` (without which there is no processor id to sample with).
# TCG emulates neither faithfully — it refuses to claim an invariant TSC at all,
# and its HPET answers every register with the same constant — so the paths that
# matter are only exercised here. Skipped, not failed, where KVM is missing.
test-kvm: test-iso $(DISK) $(K1FS_DISK)
	@if [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then \
		echo "kvm not available; skipping the hardware-clock test"; exit 0; \
	fi; \
	rm -f $(BUILD)/serial-kvm.log; \
	sh tools/http-fixture.sh start $(BUILD); \
	timeout 90 qemu-system-x86_64 -M q35 -accel kvm -cpu host,+invtsc,+rdtscp \
		-cdrom $(TEST_ISO) -boot d \
		-display none -serial file:$(BUILD)/serial-kvm.log -no-reboot \
		-device isa-debug-exit,iobase=0xf4,iosize=0x04 $(QEMU_DISK) $(QEMU_K1FS) $(QEMU_NET) -m 512M -smp 4; \
	status=$$?; sh tools/http-fixture.sh stop $(BUILD); cat $(BUILD)/serial-kvm.log; echo "qemu exit: $$status"; \
	test $$status -eq 33 \
		&& grep -q 'clock\] TSC [0-9]* MHz' $(BUILD)/serial-kvm.log \
		&& grep -q 'cpu(s) sampled the TSC' $(BUILD)/serial-kvm.log

# The allocator behind both the kernel heap and the service heap is plain logic
# over byte ranges, so it can be tested on the host: the harness keeps the
# system allocator and drives the crate directly, auditing the block list after
# every operation, with and without the supplier handing out more memory.
# `make test-heap`.
test-heap:
	@mkdir -p $(BUILD)/heaptest
	cp crates/k1k-alloc/src/lib.rs $(BUILD)/heaptest/k1k_alloc.rs
	cp tools/heap_test.rs $(BUILD)/heaptest/test.rs
	cd $(BUILD)/heaptest && rustc -O --edition 2024 -o test test.rs
	$(BUILD)/heaptest/test

fmt:
	cd kernel && cargo fmt
	cd user && cargo fmt

clippy:
	cd kernel && cargo clippy
	cd user && cargo clippy --workspace

clean:
	cd kernel && cargo clean
	cd user && cargo clean
	rm -rf $(BUILD)

# The disk images embed/verify service state; rebuild them on each run.
.PHONY: $(DISK) $(K1FS_DISK)

distclean: clean
	rm -rf $(LIMINE)
