#!/bin/sh
# Drive the shell the way a person would: boot K1K with a disk, wait for the
# prompt, type commands through the QEMU monitor (`sendkey`, which goes through
# the emulated PS/2 keyboard and so through the ring-3 `kbd` driver) and check
# that the shell's answers appear on the serial console.
#
#   tools/shell-test.sh <k1k.iso> <disk.img> <qemu flags...>
#
# Set K1FS_DISK to attach a second NVMe volume.  The image is copied into the
# temporary directory first, so the mutation tests never dirty the source.
set -eu
if [ "$#" -lt 2 ]; then
    echo "usage: K1FS_DISK=<image> $0 <k1k.iso> <disk.img> <qemu flags...>" >&2
    exit 2
fi
ISO="$1"; DISK="$2"; shift 2
K1FS_DISK="${K1FS_DISK:-}"
D="$(mktemp -d)"
LOG="$D/serial.log"; MON="$D/mon.sock"
QPID=""
cleanup() { [ -n "$QPID" ] && kill "$QPID" 2>/dev/null || true; rm -rf "$D"; }
trap cleanup EXIT
fail() { echo "FAIL: $*" >&2; echo "--- serial tail:" >&2; tail -25 "$LOG" >&2 2>/dev/null || true; exit 1; }

if [ -n "$K1FS_DISK" ]; then
    cp "$K1FS_DISK" "$D/k1fs.img"
    set -- "$@" \
        -drive "file=$D/k1fs.img,if=none,format=raw,id=nvme1" \
        -device "nvme,drive=nvme1,serial=K1K-K1FS-0001"
fi

qemu-system-x86_64 -M q35 -cdrom "$ISO" -boot d -display none -serial "file:$LOG" \
    -monitor "unix:$MON,server,nowait" -no-reboot \
    -drive "file=$DISK,if=none,format=raw,id=nvme0" -device nvme,drive=nvme0,serial=K1K-NVME-0001 \
    "$@" >/dev/null 2>&1 &
QPID=$!

wait_for() {    # wait_for <fixed string> <seconds>
    i=0
    while [ "$i" -lt "$2" ]; do
        grep -qF -- "$1" "$LOG" 2>/dev/null && return 0
        sleep 1; i=$((i + 1))
    done
    return 1
}

# Wait for text written after byte offset $2.  Each command records its offset
# before typing, which keeps the keyboard echo from satisfying an output check.
wait_for_new() { # wait_for_new <fixed string> <byte offset> <seconds>
    i=0
    while [ "$i" -lt "$3" ]; do
        if tail -c +"$(($2 + 1))" "$LOG" 2>/dev/null | grep -qF -- "$1"; then
            return 0
        fi
        sleep 1; i=$((i + 1))
    done
    return 1
}

key() { echo "sendkey $1" | socat - "UNIX-CONNECT:$MON" >/dev/null 2>&1; sleep 0.12; }
type_line() {   # type_line <text>: letters, digits, space, / . - and the v9 operators
    text="$1"
    while [ -n "$text" ]; do
        c="${text%"${text#?}"}"; text="${text#?}"
        case "$c" in
            ' ') key spc ;; '/') key slash ;; '.') key dot ;; '-') key minus ;;
            '>') key shift-dot ;;
            '|') key shift-backslash ;;
            '=') key equal ;;
            '_') key shift-minus ;;
            '$') key shift-4 ;;
            ';') key semicolon ;;
            '&') key shift-7 ;;
            '!') key shift-1 ;;
            '#') key shift-3 ;;
            '?') key shift-slash ;;
            '[') key bracket_left ;;
            ']') key bracket_right ;;
            '"') key shift-apostrophe ;;
            "'") key apostrophe ;;
            [A-Z])
                lower="$(printf '%s' "$c" | tr 'A-Z' 'a-z')"
                key "shift-$lower"
                ;;
            *) key "$c" ;;
        esac
    done
    key ret
}

MARK=0
run_cmd() {
    MARK="$(wc -c < "$LOG" | tr -d '[:space:]')"
    type_line "$1"
    wait_for_new 'k1k> ' "$MARK" 20 || fail "command did not finish: $1"
}
new_log() { tail -c +"$((MARK + 1))" "$LOG" 2>/dev/null; }
expect_new() {
    new_log | grep -qF -- "$1" || fail "$2"
}
expect_new_line() {
    new_log | tr -d '\r' | grep -qFx -- "$1" || fail "$2"
}
expect_not_new() {
    if new_log | grep -qF -- "$1"; then
        fail "$2"
    fi
}
# The keyboard echoes what is typed, so a negative check has to match a whole
# output line rather than a fragment of the command that produced it.
expect_not_new_line() {
    if new_log | tr -d '\r' | grep -qFx -- "$1"; then
        fail "$2"
    fi
}

wait_for 'k1k> ' 60 || fail "the shell never showed a prompt"
echo "ok: the shell is up and shows its prompt"

run_cmd "echo shell-works"
expect_new_line 'shell-works' "echo"
echo "ok: echo"

run_cmd "cat /README.TXT"
expect_new 'K1K disk image v1' "cat /README.TXT did not print the file"
echo "ok: cat reads a file through the file service"

run_cmd "ls /SVC"
expect_new 'SH.ELF' "ls /SVC did not list SH.ELF"
expect_new 'MANIFEST.TXT' "ls /SVC did not list MANIFEST.TXT"
echo "ok: ls lists a directory"

run_cmd "uptime"
expect_new 'up ' "uptime"
run_cmd "nosuchthing"
expect_new 'nosuchthing: not a built-in command' "an unknown command was not reported"
echo "ok: uptime, and an unknown command is reported"

run_cmd "ps"
expect_new 'PID' "ps did not print its header"
expect_new 'sh' "ps did not list the shell"
expect_new 'fs' "ps did not list the file service"
echo "ok: ps lists the tasks"

run_cmd "free"
expect_new 'heap:' "free did not print the heap stats"
expect_new 'tasks:' "free did not print the task count"
echo "ok: free"

run_cmd "head /README.TXT"
expect_new 'K1K disk image v1' "head /README.TXT did not print the file"
echo "ok: head reads a file"

run_cmd "wc /README.TXT"
expect_new '/README.TXT' "wc /README.TXT did not name the file"
echo "ok: wc counts a file"

if [ -n "$K1FS_DISK" ]; then
    run_cmd "date"
    expect_new 'UTC' "date did not print a UTC timestamp"
    echo "ok: date"

    run_cmd "uname"
    expect_new 'K1K' "uname did not print K1K"
    expect_new 'x86_64 K1OS' "uname did not print the platform"
    echo "ok: uname"

    run_cmd "warp status"
    expect_new 'warp:' "warp status printed nothing"
    echo "ok: warp status"

    run_cmd "ls /"
    expect_new 'k1fs/' "ls / did not show the virtual k1fs directory"
    echo "ok: ls / shows both volumes"

    run_cmd "find / | grep k1fs"
    expect_new '/k1fs/' "find / did not cross into the k1fs mount"
    echo "ok: find crosses from / into /k1fs"

    run_cmd "cd /k1fs"
    run_cmd "pwd"
    expect_new '/k1fs' "cd /k1fs did not change the working directory"
    run_cmd "ls"
    expect_new 'README.k1fs' "ls in /k1fs did not list README.k1fs"
    echo "ok: cd, pwd, and ls use the K1FS namespace"

    run_cmd "find /k1fs | grep README.k1fs"
    expect_new '/k1fs/README.k1fs' "find /k1fs did not print the full K1FS path"
    echo "ok: find walks the K1FS volume"

    run_cmd "mkdir /k1fs/srv"
    run_cmd "write /k1fs/srv/hello.conf port8080"
    run_cmd "cat /k1fs/srv/hello.conf"
    expect_new 'port8080' "write/cat did not preserve port8080"
    echo "ok: mkdir, write, and cat on K1FS"

    run_cmd "mv /k1fs/srv/hello.conf /k1fs/srv/app.conf"
    run_cmd "cat /k1fs/srv/app.conf"
    expect_new 'port8080' "mv did not preserve the file contents"
    echo "ok: mv within K1FS"

    run_cmd "rm /k1fs/srv/app.conf"
    run_cmd "rmdir /k1fs/srv"
    run_cmd "ls /k1fs"
    expect_new 'README.k1fs' "K1FS root disappeared during cleanup"
    expect_not_new 'srv' "rm/rmdir left /k1fs/srv behind"
    echo "ok: rm and rmdir on K1FS"

    run_cmd "echo first-line > /k1fs/redir.txt"
    run_cmd "cat /k1fs/redir.txt"
    expect_new_line 'first-line' "echo > did not write the file"
    run_cmd "echo second-line >> /k1fs/redir.txt"
    run_cmd "cat /k1fs/redir.txt"
    expect_new_line 'first-line' ">> did not keep the first line"
    expect_new_line 'second-line' ">> did not append the second line"
    run_cmd "rm /k1fs/redir.txt"
    run_cmd "ls /k1fs"
    expect_not_new 'redir.txt' "rm did not remove the redirection target"
    echo "ok: > overwrites and >> appends on K1FS"

    run_cmd "run /SVC/CHELLO.ELF k1k-arg1 k1k-arg2"
    expect_new 'chello: argv[1]=k1k-arg1' "run did not pass arguments to argv"
    expect_new 'exited with 0' "run /SVC/CHELLO.ELF with arguments did not exit with 0"
    echo "ok: run passes arguments to the program"

    run_cmd "echo echo from-k1fs > /k1fs/v9.sh"
    run_cmd "source /k1fs/v9.sh"
    expect_new_line 'from-k1fs' "source did not run a script from /k1fs"
    run_cmd "rm /k1fs/v9.sh"
    echo "ok: source reads a script from /k1fs"
else
    echo "ok: K1FS checks skipped (set K1FS_DISK to enable them)"
fi

# --- run / runbg / kill: starting and stopping programs from the shell ---
run_cmd "run /SVC/CHELLO.ELF"
expect_new 'chello: done' "run /SVC/CHELLO.ELF did not print chello: done"
expect_new 'exited with 0' "run /SVC/CHELLO.ELF did not report exit code 0"
echo "ok: run starts a program and waits for its exit code"

run_cmd "runbg /SVC/HELLO.ELF"
expect_new 'started hello as pid' "runbg did not report the new pid"
BG_PID=$(new_log | grep -oE 'started hello as pid [0-9]+' | grep -oE '[0-9]+$' | head -1)
if [ -z "$BG_PID" ]; then
    fail "could not extract pid from runbg output"
fi
run_cmd "ps"
if ! new_log | grep -qE "^$BG_PID "; then
    fail "ps did not list the background task (pid $BG_PID)"
fi
run_cmd "kill $BG_PID"
expect_new "killed pid $BG_PID" "kill $BG_PID did not confirm"
echo "ok: runbg, ps, and kill manage a background program"

# --- pipes, grep, env/export and hexdump (shell v6) ---
run_cmd "ps | grep sh"
expect_new 'sh' "ps | grep sh did not filter the task list"
echo "ok: ps | grep sh"

run_cmd "ls /SVC | grep SH.ELF"
expect_new 'SH.ELF' "ls /SVC | grep SH.ELF did not print the entry"
echo "ok: ls /SVC | grep SH.ELF"

run_cmd "export K1K_ROLE=server"
run_cmd "env | grep K1K_ROLE"
expect_new 'K1K_ROLE=server' "env did not show the exported variable"
echo "ok: export and env"

run_cmd "hexdump /README.TXT 16"
expect_new '00000000' "hexdump did not print an offset column"
expect_new 'K1K' "hexdump did not show the ASCII column"
echo "ok: hexdump"

# --- text filters and small utilities (shell v7) ---
run_cmd "seq 3"
expect_new_line '1' "seq 3 did not print 1"
expect_new_line '3' "seq 3 did not print 3"
echo "ok: seq n"

run_cmd "seq 2 4"
expect_new_line '2' "seq 2 4 did not print 2"
expect_new_line '4' "seq 2 4 did not print 4"
echo "ok: seq a b"

run_cmd "ls /SVC | sort -r"
expect_new 'SH.ELF' "sort -r did not print the entries"
echo "ok: sort -r"

run_cmd "seq 5 | tail 2"
expect_new_line '4' "tail 2 did not print the fourth line"
expect_new_line '5' "tail 2 did not print the fifth line"
echo "ok: tail n"

run_cmd "seq 5 | tail -n 3"
expect_new_line '3' "tail -n 3 did not print the third line"
echo "ok: tail -n"

run_cmd "hostname"
expect_new_line 'k1os' "hostname did not print the default name"
echo "ok: hostname"

run_cmd "ls /SVC | grep -i sh.elf"
expect_new 'SH.ELF' "grep -i did not match case-insensitively"
echo "ok: grep -i"

run_cmd "seq 3 | grep -c 2"
expect_new_line '1' "grep -c did not count the matching lines"
echo "ok: grep -c"

run_cmd "echo \$K1K_ROLE"
expect_new_line 'server' "echo \$VAR did not expand the exported variable"
echo "ok: echo \$VAR"

run_cmd "df"
expect_new 'fat16' "df did not report fat16 root volume"
expect_new 'k1fs' "df did not report k1fs volume"
echo "ok: df"

run_cmd "ifconfig"
expect_new '10.0.2.15' "ifconfig did not report leased IP"
expect_new 'RX packets' "ifconfig did not report RX/TX counters"
echo "ok: ifconfig"

run_cmd "ss"
expect_new 'LISTEN' "ss did not report listening TCP socket"
expect_new ':8080' "ss did not report k1srv :8080"
echo "ok: ss"

# --- server utilities (shell v8) ---
# `find` prints whole virtual paths, and the pipe proves it composes.
run_cmd "find /SVC | grep SH.ELF"
expect_new '/SVC/SH.ELF' "find /SVC did not print the full virtual path"
echo "ok: find /SVC | grep SH.ELF"

# `/` is already in type_line, so cut is tested without needing the keyboard
# to produce `:` (shift-semicolon).
run_cmd "echo a/b/c | cut -d / -f 2"
expect_new_line 'b' "cut -d / -f 2 did not print the second field"
echo "ok: cut -d / -f 2"

run_cmd "echo hello | tr a-z A-Z"
expect_new_line 'HELLO' "tr a-z A-Z did not translate the text"
echo "ok: tr a-z A-Z"

run_cmd "which df"
expect_new_line 'builtin: df' "which df did not report a built-in"
run_cmd "which nosuchcmd"
expect_new_line 'nosuchcmd: not found' "which did not report a missing command"
echo "ok: which"

run_cmd "sha256 /README.TXT"
SHA_LINE=$(new_log | tr -d '\r' | grep -E '^[0-9a-f]{64}  /README\.TXT$' | head -1)
if [ -z "$SHA_LINE" ]; then
    fail "sha256 /README.TXT did not print a 64-hex digest and the path"
fi
echo "ok: sha256 prints <64-hex>  <path>"

run_cmd "true"
expect_not_new 'not a built-in command' "true was not accepted as a built-in"
run_cmd "false"
expect_not_new 'not a built-in command' "false was not accepted as a built-in"
echo "ok: true and false are silent no-ops"

run_cmd "dmesg 5"
expect_new ']' "dmesg did not print kernel log entries"
echo "ok: dmesg"

# --- lists, exit status, test / [ / diff / basename / dirname and source
# (shell v9) ---
run_cmd "true && echo and-ok"
expect_new_line 'and-ok' "&& did not run the next command after a success"
run_cmd "false && echo and-bad"
expect_not_new_line 'and-bad' "&& ran the next command after a failure"
run_cmd "false || echo or-ok"
expect_new_line 'or-ok' "|| did not run the next command after a failure"
run_cmd "true || echo or-bad"
expect_not_new_line 'or-bad' "|| ran the next command after a success"
run_cmd "echo one ; echo two"
expect_new_line 'one' "; did not run the first command"
expect_new_line 'two' "; did not run the second command"
echo "ok: ; && || lists"

run_cmd "true ; echo \$?"
expect_new_line '0' "\$? did not expand to 0 after a success"
run_cmd "false ; echo \$?"
expect_new_line '1' "\$? did not expand to 1 after a failure"
run_cmd "nosuchthing ; echo \$?"
expect_new_line '127' "\$? did not expand to 127 after an unknown command"
run_cmd "cat /NOPE.TXT ; echo \$?"
expect_new_line '1' "\$? did not expand to 1 after a failed built-in"
run_cmd "run /SVC/CHELLO.ELF ; echo \$?"
expect_new_line '0' "run did not report the exit status of the program"
run_cmd "run /SVC/CHELLO.ELF && echo run-ok"
expect_new_line 'run-ok' "&& did not run after a program that exited with 0"
run_cmd "run /SVC/NOPE.ELF || echo run-failed"
expect_new_line 'run-failed' "|| did not run after a program that could not be started"
echo "ok: \$? carries the real exit status"

run_cmd "test -f /README.TXT ; echo \$? ; test -f /NOPE.TXT ; echo \$?"
expect_new_line '0' "test -f on an existing file did not report 0"
expect_new_line '1' "test -f on a missing file did not report 1"
run_cmd "test -d /SVC ; echo \$? ; test -d /README.TXT ; echo \$?"
expect_new_line '0' "test -d on a directory did not report 0"
expect_new_line '1' "test -d on a file did not report 1"
run_cmd "test -e /README.TXT ; echo \$? ; test -n abc ; echo \$? ; test -z abc ; echo \$?"
expect_new_line '0' "test -e on an existing path did not report 0"
expect_new_line '1' "test -z on a non-empty string did not report 1"
run_cmd "test a = a ; echo \$? ; test a != b ; echo \$?"
expect_new_line '0' "test = and != did not report 0"
run_cmd "test 2 -eq 2 ; echo \$? ; test 2 -ne 2 ; echo \$?"
expect_new_line '0' "test -eq did not report 0"
expect_new_line '1' "test -ne did not report 1"
run_cmd "test 2 -lt 3 ; echo \$? ; test 3 -le 2 ; echo \$?"
expect_new_line '0' "test -lt did not report 0 for 2 < 3"
expect_new_line '1' "test -le did not report 1 for 3 <= 2"
run_cmd "test 3 -gt 2 ; echo \$? ; test 2 -ge 3 ; echo \$?"
expect_new_line '0' "test -gt did not report 0 for 3 > 2"
expect_new_line '1' "test -ge did not report 1 for 2 >= 3"
run_cmd "test ! -f /NOPE.TXT ; echo \$?"
expect_new_line '0' "test ! did not negate a false test"
run_cmd "[ -f /README.TXT ] ; echo \$?"
expect_new_line '0' "[ -f ] on an existing file did not report 0"
run_cmd "[ ! -d /SVC ] ; echo \$?"
expect_new_line '1' "[ ! -d ] did not negate a true test"
run_cmd "[ -f /README.TXT ; echo \$?"
expect_new_line '2' "[ without a closing bracket did not report 2"
echo "ok: test and [ ]"

run_cmd "diff /README.TXT /README.TXT ; echo \$?"
expect_new_line '0' "diff of a file with itself did not report 0"
run_cmd "diff /README.TXT /SVC/MANIFEST.TXT ; echo \$?"
expect_new_line '1' "diff of two different files did not report 1"
run_cmd "write /V9A.TXT alpha"
run_cmd "write /V9B.TXT beta"
run_cmd "diff /V9A.TXT /V9B.TXT ; echo \$?"
expect_new_line '1' "diff of two different files did not report 1"
expect_new '< alpha' "diff did not print the left side"
expect_new '> beta' "diff did not print the right side"
run_cmd "write /V9B.TXT alpha"
run_cmd "diff /V9A.TXT /V9B.TXT ; echo \$?"
expect_new_line '0' "diff of two equal files did not report 0"
run_cmd "diff /V9A.TXT /NOPE.TXT ; echo \$?"
expect_new_line '2' "diff with a missing file did not report 2"
echo "ok: diff reports 0, 1 and 2"

run_cmd "basename /SVC/SH.ELF"
expect_new_line 'SH.ELF' "basename did not print the last component"
run_cmd "basename /SVC/SH.ELF .ELF"
expect_new_line 'SH' "basename did not strip the suffix"
run_cmd "dirname /SVC/SH.ELF"
expect_new_line '/SVC' "dirname did not print the directory part"
run_cmd "dirname SH.ELF"
expect_new_line '.' "dirname of a bare name did not print ."
echo "ok: basename and dirname"

run_cmd "echo visible # a trailing comment"
expect_new_line 'visible' "a trailing comment was not dropped"
run_cmd "# a whole-line comment"
expect_not_new 'not a built-in command' "a comment line was run as a command"
echo "ok: # comments"

run_cmd "echo echo sourced-one > /V9.SH"
run_cmd "echo echo sourced-two >> /V9.SH"
run_cmd "source /V9.SH"
expect_new_line 'sourced-one' "source did not run the first line of the script"
expect_new_line 'sourced-two' "source did not run the second line of the script"
run_cmd "echo \"test -f /README.TXT && echo found-it\" > /V9L.SH"
run_cmd "source /V9L.SH"
expect_new_line 'found-it' "source did not run a list inside a script"
run_cmd "source /NOPE.TXT ; echo \$?"
expect_new_line '2' "source of a missing file did not report 2"
run_cmd "rm /V9A.TXT"
run_cmd "rm /V9B.TXT"
run_cmd "rm /V9.SH"
run_cmd "rm /V9L.SH"
echo "ok: source runs a script line by line"

run_cmd "which test"
expect_new_line 'builtin: test' "which did not report test as a built-in"
run_cmd "which source"
expect_new_line 'builtin: source' "which did not report source as a built-in"
echo "ok: which knows the v9 built-ins"

echo "shell-test: all passed"

