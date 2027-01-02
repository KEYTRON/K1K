# Дорожная карта K1K

Стадия: 1.0.0-alpha.3

Этапы идут по порядку: `[x]` — сделано, `[ ]` — в планах. Текущий этап — первый незавершённый.

## Загрузка и базовое ядро
- [x] Загрузка через Limine (BIOS и UEFI), лог в COM1 и на framebuffer
- [x] GDT/TSS, IDT; исключение в ring 3 убивает только виновную задачу
- [x] Физическая и виртуальная память, отдельные адресные пространства, куча ядра
- [x] ACPI, таймер Local APIC, маршрутизация через I/O APIC
- [x] Вытесняющий планировщик (round-robin, квант 10 мс)
- [x] SMP: per-CPU блоки через GS base и `swapgs`

## Капабилити и драйверы в ring 3
- [x] Таблицы капабилити и синхронные эндпоинты IPC
- [x] Передача капабилити в сообщениях (права ∩ маска)
- [x] Объекты памяти и DMA-память
- [x] Капабилити на PCI-устройства, прерывания (ISA и MSI-X) и порты ввода-вывода
- [x] Драйвер клавиатуры PS/2 в ring 3
- [x] Драйвер NVMe в ring 3 с прерываниями MSI-X

## Сервисы с диска
- [x] ring 3 через `syscall`/`sysret`, 22 сисколла
- [x] Загрузчик ELF64 и рантайм `k1k-rt` для сервисов на Rust
- [x] Супервизор перезапускает упавшие сервисы (с backoff)
- [x] Файловый сервер FAT (только чтение) поверх NVMe
- [x] Сервисы грузятся с диска из `/SVC` через `spawn`

## Файлы и запуск сервисов
- [x] Файловый протокол (`open`/`read`/`stat`/`list` через разделяемый буфер),
  чтобы сервисы сами читали файлы
- [x] Передача капабилити и аргументов запускаемым сервисам в порядке
  манифеста, чтобы сервис находил свой файловый сервис по имени, а не по
  номеру слота
- [x] Манифест сервисов на диске вместо «всё из /SVC»: запускается только то,
  что перечислено в `/SVC/MANIFEST.TXT`
- [x] Куча каждой задаче ring 3 и `k1k-rt` как её глобальный аллокатор
  (проверен на хосте по своему списку блоков, `make test-heap`)
- [x] Один аллокатор на ядро и сервисы: крейт `k1k-alloc`, на хосте проверен и
  с фиксированной кучей сервиса, и с растущей кучей ядра

## Ядро: время, уведомления, отзыв прав
- [x] Асинхронные уведомления: объект `Notify` — счётчик событий с задачами,
  которые на нём ждут, так что событие, пришедшее до ожидания, не теряется.
  `SIGNAL` и `WAIT` — разные права; `irq_bind` умеет доставлять прерывание
  сигналом, что и использует клавиатурный драйвер в ring 3
- [x] IPI: TLB shootdown (перед освобождением адресного пространства и после
  изменения общей половины ядра) и удалённое перепланирование (проснувшаяся
  задача вытаскивает простаивающий CPU из `hlt`, а не ждёт следующего тика)
- [x] Часы HPET/TSC: TSC, измеренный по PIT и используемый только там, где CPU
  говорит об инвариантности; HPET, найденный в ACPI и на шине PCI, с
  замаскированными таймерами и посчитанной частотой; счётчик тиков как запасной
  вариант. База выбирается при загрузке, из неё построены сисколл `time` и
  `uptime_ms()`, а показания TSC всех CPU сверяются между собой. `make test-kvm`
  гоняет автотест на собственных часах хоста — единственное место, где этим путям
  можно верить: TCG не эмулирует ни то, ни другое
- [x] Отзыв капабилити: спавнеру сообщается, в какие слоты попали его выдачи,
  `cap_revoke` забирает капабилити обратно, отозванный слот — надгробие, которое
  не переиспользуется, а разбор задачи снимает её таблицу. Чтобы забрать что-то у
  чужой задачи, нужно `Control`, и оно проверяется раньше поиска задачи
- [x] Планировщик без единого глобального лока: своя очередь на каждый CPU,
  work stealing с ограниченным числом попыток, свои списки спящих задач, а таблица
  задач осталась только на медленных путях. Задача находится ровно в одном месте,
  и это один CAS на каждое перемещение. Пробуждение задачи, которая ещё стоит на
  стеке другого CPU, оставляется тому CPU; под локом не выполняется ничего, что
  может ждать другой CPU (задача создаётся до блокировки таблицы, все локи берутся
  с выключенными прерываниями); задача не подвешивается внутри прерывания,
  пришедшего из ring 3 — такой тик ждёт её следующего syscall
- [x] Возврат памяти загрузчика в PMM
- [x] Растущая куча ядра: окно в 1 GiB, на старте ничего не маппится, мегабайты
  берутся у PMM по мере надобности, а новые страницы объявляются остальным CPU
  после возврата прерываний

- [x] Вытеснение ring-3 кода в произвольной точке (`ret_from_user`): `trap_dispatch` обрабатывает отложенный `resched` на выходе из trap после EOI при `IF=0` до `swapgs; iretq` (безопасно при миграции между CPU); доказано автотестом ring-3 CPU-hog без единого syscall (`sched] ring-3 preemption (ret_from_user): ok`) в TCG и KVM

## K1OS на K1K
- [x] K1OS загружается на K1K (boot-тест в CI на каждый push)
- [x] Доставка бинарников сервисов в `/SVC` пакетами WARP: каждый сервис — пакет платформы `k1k-x86_64`, а `make disk` собирает `/SVC` и `MANIFEST.TXT` через `warp --root … --platform k1k-x86_64 install` (WARP 0.4.12; сам WARP на K1K пока не запускается, нужна libc)
- [x] Серверный терминал и shell `sh` v9 поверх K1K: `kbd` шлёт клавиши в `sh`, тот отвечает через `Console` (`console_write`); опциональные капабилити в манифесте (`?k1fs`, `?net`, `control`), виртуальное пространство путей `/` (FAT16) + `/k1fs` (K1FS), UTF-8 `ls` (`LIST2`), `SYS_TASK_LIST` (`ps`, `free`), `SYS_WAIT`/`SYS_KILL` и одноразовый запуск программ с аргументами (`run <path> [args...]`, `runbg <path> [args...]`, `kill <pid>`), `SYS_DMESG` (`dmesg`), списки команд (`;`, `&&`, `||`) с пробросом кода возврата `$?`, комментарии `#`, `source <script>`, `test` / `[ ... ]`, `diff`, `basename`, `dirname`, конвейеры (`|`), перенаправление вывода (`>` / `>>`), `grep` (`-i`/`-v`/`-c`), `tail`, `sort` (`-r`), `uniq` (`-c`), `tee` (`-a`), `find`, `cut`, `tr`, `sha256`, `which`, `true`/`false`, `seq`, `sleep`, `hostname`, `echo $VAR`, `df` (`STATFS`), `ifconfig` (`netproto::INFO`), `ss` (`netproto::SOCKS`), `env`/`export`, `hexdump`, статус пакетов `warp`, `resolve`, `head`, `wc`, `cd pwd cat write touch mkdir rm rmdir mv cp stat date uname clear uptime mem ver help`; проверяется вводом через QEMU (`make test-shell`)
- [x] Часы реального времени (CMOS RTC → `SYS_CLOCK_REALTIME`, `libc time()`, `date` в shell) и аппаратная энтропия (`RDRAND` с CPUID-проверкой и SplitMix64 fallback → `SYS_GETRANDOM`, `k1kc_entropy`), проверяется в `make test` (`chello: rtc/rng: ok`)
- [x] Первая библиотека C для K1K (`libc/`): string/stdlib/stdio/ctype/errno/assert/time поверх небольшого слоя сисколлов на Rust (`user/libc-sys`); обычные программы на C собираются под `k1k-x86_64` и работают в ring 3 как сервисы (`user/c/chello`, доставляется WARP-пакетом; `make libc`, `make test-libc`)
- [x] POSIX-слой в `libc/` (`open`/`read`/`write`/`lseek`/`close`/`stat`/`fstat` поверх `/` FAT16 и `/k1fs` K1FS, `opendir`/`readdir`/`rewinddir`/`closedir`, `getcwd`/`chdir`/`access`/`isatty`/`sleep`/`usleep`/`nanosleep`, `poll`, `strtok_r`/`strcasecmp`/`strdup`/`strndup`, heapsort `qsort`/`bsearch`, `getopt`, `gmtime_r`/`strftime`, `dirname`/`basename`, `strtol`/`strtoul`/`strtoll`/`strtoull`, `realpath`, `fseek`/`rewind`/`ferror`/`clearerr`/`ungetc`, `sscanf`/`vsscanf`, `fnmatch`, разбор `argv`/`envp` из аргументов запуска, `getpid`, `posix_spawn`/`waitpid`/`kill`, `getenv`/`setenv`/`unsetenv`, `clock_gettime`/`gettimeofday`, `rmdir`, POSIX-сокеты `socket`/`connect`/`bind`/`listen`/`accept`/`send`/`recv`/`sendto`/`recvfrom` + `inet_pton`/`inet_ntop` поверх `netproto`, а также `mmap`/`munmap` и крупный `malloc` на прямых страницах), проверяется в `chello: posix/env/clock: ok`, `chello: mmap/large-malloc: ok`, `chello: getpid: ok`, `chello: proc-api: ok`, `chello: posix-dir-cwd: ok`, `chello: posix-v4: ok`, `chello: posix-v5: ok`, `netget: posix-socket: ok` и хост-тестах (`make test-libc`)
- [ ] Полноценная libc (кандидат — musl): полноценные `fork()`/`execve()`, сигналы, pthreads и динамическая линковка для немодифицированных сторонних POSIX-программ
- [x] Сетевой драйвер: `net`, сервис virtio-net в ring 3 (современный virtio через PCI capabilities, новый сисколл `dev_config`); находит шлюз по ARP и пингует его в `make test`
- [x] DHCP-клиент в `net`: получает адрес, роутер и DNS (проверяется в `make test`)
- [x] У `net` теперь свой небольшой стек (Ethernet, ARP, IPv4, ICMP echo, UDP с контрольными суммами) и DNS-резолвер; сервис остаётся жить и отвечает на ARP и ping. DNS только пишется в лог, `make test` его не требует (в CI может не быть внешнего резолвера)
- [x] TCP-клиент в `net` (одно соединение, приём по порядку, отправка с повтором) и сокетоподобный IPC-протокол (`netproto`); сервис `nettest` в `make test` скачивает файл по HTTP с хоста; неблокирующий `recv` (сисколл 5, `nonblock`)
- [x] Writable compatibility volume, первый безопасный срез: FAT16 создаёт
  новый root 8.3-файл через IPC `fs → blk → NVMe`; FAT-chain/payload пишутся
  до directory entry, а `make test` после QEMU заново монтирует образ и
  проверяет запись. Это не общий POSIX API и не WARP store.
- [x] FAT16 compatibility API: подкаталоги, controlled replace, unlink и
  rename с явно описанной crash-семантикой. Порядок записей задокументирован
  в `user/svc/fs/src/fat.rs`: приватное состояние FAT и полезная нагрузка
  пишутся до публикации directory entry (create/mkdir), при replace запись
  перенаправляется одним секторным write, а старая цепочка освобождается
  после; unlink сначала помечает имя удалённым и лишь потом освобождает
  цепочку, поэтому сбой питания теряет кластеры, но не оставляет висячую
  запись. IPC-опкоды `MKDIR`/`CREATE` (с флагом `CREATE_REPLACE`)/
  `UNLINK`/`RENAME`, клиент `FileClient::{mkdir,create,unlink,rename}`;
  rename — только внутри одного каталога, rmdir нет. Проверяется хост-
  регрессией `make test-fat` (на отдельном образе, чтобы не мешать гостю)
  и сервисом `fatwrite` в QEMU с повторным монтированием после выхода.
  C-адаптер: `k1kc_mkdir/create/unlink/rename` в `user/libc-sys`, поверх них
  `mkdir`/`unlink`/`rename` в libc с errno (EEXIST/ENOTDIR/ENOSPC), chello
  гоняет всё это в `make test`; create с контентом — k1kc_create, у сервиса
  нет open-for-write. Дальше: либо миграция данных, либо переход WARP на K1FS
- [x] K1FS plain (срезы 1–7): нативная crash-safe ФС K1OS (A/B superblocks,
  CoW-метаданные, CRC32, extent, UTF-8 каталоги, FLUSH-барьер в NVMe/blkproto,
  атомарный cross-directory rename, rmdir, живое освобождение блоков, хост-
  регрессия с обрывом питания на каждой записи) и отдельный ring-3 сервис
  `k1fs` поверх второго NVMe (`blk1`) с `blkproto::INFO`, `fsproto::LIST2`
  (UTF-8) и `RMDIR`; проверяется `k1fscheck` и повторным монтированием
  `mkfs-k1fs verify` после QEMU в `make test`; проект:
  [docs/K1FS.ru.md](docs/K1FS.ru.md)
- [x] K1FS срез 8: WARP store (`/warp/{store,staging,active,prev}`) и атомарная активация/откат пакетов на нативном томе K1FS (52+16 power-cut тестов `FaultDisk`, проверка в ring-3 `k1fscheck` + `mkfs-k1fs verify` после ребута) плюс двухтомный VFS `/` + `/k1fs` и `rmdir` в `user/libc-sys`/`libc`
- [x] K1FS-CRYPT срез 1 (только opt-in): автономный `user/svc/fs/src/k1fs_crypt.rs` (`BLAKE2b` RFC 7693, `Argon2id` RFC 9106, `ChaCha20-Poly1305` RFC 8439, 4 passphrase-слота для DEK, затирание ключей в памяти через volatile, `CryptDisk<D>` с per-block nonce/tag, без hidden volumes и backdoor/escrow API), проверен на официальных RFC-векторах + power-cut тестах (`make test-k1fs`) и `mkfs-k1fs format-crypt`/`verify-crypt`
- [x] K1FS-CRYPT срез 2: прозрачное определение `K1CR` vs plain в ring-3 сервисе `user/svc/k1fs` (`Plain`/`Locked`/`Unlocked` через `k1fs_volume.rs`), опкоды `fsproto` `CRYPT_STATUS`/`CRYPT_UNLOCK`/`CRYPT_LOCK` и методы `FileClient`, энтропия `SYS_GETRANDOM`, volatile-затирание пароля/DEK/inline-буферов, куча `k1fs` 72 MiB под Argon2id, хост-тесты жизненного цикла (`make test-k1fs`) и e2e-прогон в QEMU (`make test-k1fs-crypt`)
- [ ] K1FS-CRYPT в продакшене: независимое crypto-review, ML-KEM recovery slots и интерактивный ввод пароля при загрузке в `sh`/init
- [x] Серверная сеть `net` v2: неблокирующий реактор, пул TCP-сокетов (`MAX_SOCKS=8`), пассивное открытие TCP (`LISTEN`/`ACCEPT`/`SOCK_SEND`/`SOCK_RECV`/`SOCK_CLOSE` в `netproto`) параллельно с исходящими клиентами (`netget`, `warpcheck`); ring-3 HTTP-сервер `k1srv` на `:8080` (`/status`, `/k1fs`, `/metrics` JSON с живой телеметрией `netproto::INFO`/`SOCKS` и `fsproto::STATFS`, `/dmesg` из 32 KiB IRQ-безопасного кольцевого буфера `klog` через `SYS_DMESG = 35`), проверяемый с хоста через QEMU `hostfwd` (`k1srv-probe.sh`) в `make test`
- [x] Сетевой стек `net` v3: прерывания MSI-X в `virtio-net` (`dev_irq` + `Notify` с фолбэком), таблица маршрутов IPv4 (LPM), сборка IPv4-фрагментов (reassembly) и UDP-сокеты по IPC (`UDP_BIND`/`UDP_SENDTO`/`UDP_RECVFROM`/`UDP_CLOSE`, пул до 8 сокетов) с UDP-ответчиком `k1srv:8081`, проверяемым с хоста через QEMU `hostfwd` в `make test`
- [x] TLS на K1K: BearSSL (в `third_party/bearssl`, MIT) собирается без ОС поверх нашей libc; `netget` в `make test` скачивает файл по HTTP и по HTTPS (TLS 1.2, ECDHE-ECDSA-AES256-GCM) с хоста, закрепляя открытый ключ сервера
- [x] Та часть libcurl, которой пользуется WARP, нативно (`libc/curl`, заголовок `curl/curl.h`): easy-интерфейс с URL, колбэками записи и прогресса, заголовками, POST, HEAD, редиректами, таймаутами, HTTP и HTTPS поверх `net` и BearSSL, плюс `RESOLVE` (DNS по IPC) в `netproto`; `make test` проверяет GET, HTTPS, HEAD, 404 с `FAILONERROR`, редирект и колбэк прогресса. Это не сам libcurl: ему нужна почти вся POSIX
- [x] Что WARP требует от POSIX на K1K: записываемая K1FS (`/k1fs`), `stat`/`rename`/`unlink`/`rmdir`, запуск и ожидание процессов (`SYS_SPAWN_DESC`/`SYS_WAIT`/`SYS_KILL`), время (`time`/`clock_gettime`), `getenv`/`setenv`, `socket()` и `mmap`/`malloc` на прямых страницах
- [x] WARP на самом K1K (`user/c/warp` поверх `/k1fs/warp`): скачивает подписанные `.warp` (`tar.gz`) архивы по HTTP через `libc/curl`, проверяет Ed25519-подпись (Monocypher) и SHA-256 (BearSSL, отклоняет подменённые архивы), распаковывает автономным RFC 1951/1952 `inflate.h` + ustar `tar` и выполняет атомарную установку, обновление и откат пакетов на нативном K1FS (`make test` + `mkfs-k1fs verify-warp`)
- [ ] Необязательный сторонний антивирус: ClamAV (с явной пометкой, что он не наш) пакетом WARP, позже сервис `scan`, который `fs`/WARP спрашивают перед запуском бинаря, по образцу Defender; нужны полноценная libc и сокеты
- [x] Сервис `warp-init` (шаг 1, офлайн): `tools/warp-disk.sh` формирует и подписывает Ed25519 локальный индекс `/SVC/SVC.IDX` (`SVC.SIG`, `PUBKEY.HEX`); ring-3 сервис `user/c/warpinit` при старте проверяет подпись, отклоняет подмену и сверяет SHA-256 (BearSSL) всех `/SVC/*.ELF` без блокировки загрузки, проверяется в `make test`
- [x] Сервис `warp-init` (шаг 2, онлайн): сверяет `/SVC` с удалённым подписанным `svc-index.json` (`Ed25519` + защита от отката по `index_version` / RFC3339 `expires` с отказом на старый индекс), скачивает и проверяет по SHA-256 обновления в `/k1fs/warp/pending/` для активации при следующей загрузке, ведёт состояние пробной загрузки `boot-trial.txt` с откатом для системных сервисов (`fs`, `blk`, `net`, `warpinit`) и безопасно пропускает онлайн-шаг офлайн (`make test` + `warpinit-test`)
- [ ] Драйвер GPU NVIDIA — сервис в ring 3 поверх прошивки GSP (по образцу драйвера nova в Linux), доставка через WARP

## Другие архитектуры
Сейчас K1K работает только на x86_64: весь код платформы (GDT/IDT, APIC, ACPI) написан под неё.
- [x] Слой `arch/` отделён от общего кода ядра (фасад `kernel/src/arch/mod.rs` поверх приватного `#[cfg(target_arch = "x86_64")] mod x86_64` и `cpu.rs`; ноль прямых ссылок на `arch::x86_64` вне `kernel/src/arch/`)
- [ ] aarch64 в QEMU (`virt`): контроллер прерываний GIC, таймер ARM, загрузка через Limine по UEFI
- [ ] CI на aarch64
- [ ] Apple Silicon: контроллер прерываний AIC, загрузка через m1n1 и U-Boot
- [ ] RISC-V (riscv64) — когда появится реальная плата для тестов

## Мелкие известные недоработки
Шероховатости, замеченные по ходу; ничто не мешает текущей работе, но все стоит закрыть.
- [x] Точный `uptime_ns()` и замер ping RTT в микросекундах: `net` делает spin-yield перед сном и логирует `ping 10.0.2.2: reply, <N> bytes, <M> us` поверх `SYS_TIME` (`clock::now_ns()`), проверяется в `make test`
- [x] `net` работает по прерываниям MSI-X (`dev_irq` + `Notify`, поллинг оставлен лишь как фолбэк)
- [x] В `net` добавлены таблица маршрутов IPv4 (LPM) и сборка IPv4-фрагментов (legacy transitional virtio-net намеренно не поддерживается)
- [x] `net` обслуживает до 8 одновременных TCP-сокетов (`LISTEN`/`ACCEPT`) и до 8 UDP-сокетов (`UDP_BIND`/`SENDTO`/`RECVFROM`/`CLOSE`) по IPC параллельно с исходящими клиентами
- [x] Локальный UDP DNS-резолвер на хосте (`tools/fixture-server.py` на `:18793`, отвечает `k1k.test` / `fixture.k1k.test` → `10.0.2.2`), интегрирован в загрузку `net` и `netproto::RESOLVE`; `net] dns: k1k.test is 10.0.2.2` теперь обязательно проверяется в `make test` без внешнего интернета
- [x] `make test-kvm` добавлен в CI (`.github/workflows/ci.yml` запускает `make test-kvm` и сохраняет `build/serial-kvm.log`)
- [x] WARP 0.4.14 опубликован для всех 5 платформ (`linux-x86_64`, `linux-x86_64-static`, `linux-aarch64` через OrbStack, `macos-aarch64` и Termux `android-aarch64`) в GitHub Releases (`v0.4.14`) и в подписанном WARP-репозитории `k1os` (`KEYTRON/K1OS@packages`, синхронизировано с GitHub/GitLab/Forgejo)
- [x] Ссылка на raw-индекс GitVerse у WARP-репозитория `k1os` проверена
  (2026-11-10): анонимного raw у GitVerse нет (веб-путь отдаёт 404, Public
  API требует токен даже для публичных репо), поэтому зеркало индекса пока
  неработоспособно; сами `.warp` анонимно скачиваются через git-lfs
  `info/lfs/objects/<sha256>` (sha256 совпадает с oid). Варианты — в ROADMAP
  WARP; зеркало GitLab проверено и работает
- [ ] Незакоммиченные правки `ci/runner/*` в K1OS относятся к раннеру другого проекта и ждут решения владельца
- [x] `k1kc_entropy` переведена на ядерный сисколл `SYS_GETRANDOM` (аппаратный `RDRAND` при поддержке CPU с явным SplitMix64 fallback; `virtio-rng` остаётся опциональным улучшением)
- [x] Проверка цепочки X.509-сертификатов в `libc/curl` (`CURLOPT_CAINFO` из PEM-файла и `CURLOPT_CAINFO_BLOB`) через BearSSL `br_x509_minimal` и часы CMOS RTC (`netget: tls/x509-ca: ok`, `netget: tls/untrusted-ca: refused`); остаётся упаковать публичный бандл корневых CA пакетом WARP
- [x] Подмножество `libc/curl` говорит по HTTP/1.1 (`Host`, `Connection: close`), декодирует `Transfer-Encoding: chunked` (`netget: http11/chunked: ok`, хост-тесты) и поддерживает `CURLOPT_CAINFO` / `CURLOPT_CAINFO_BLOB`
