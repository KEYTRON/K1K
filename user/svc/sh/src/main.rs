//! sh — the interactive ring-3 shell on K1K.
//!
//! The shell has no authority of its own beyond its manifest grants.  `fs`
//! provides the FAT16 compatibility volume, while the optional `k1fs` grant
//! provides a second, native volume mounted at `/k1fs`.  Paths are normalized
//! in that virtual namespace before they are sent to either file service.
//!
//! It reads one key at a time, edits the line itself (echo, backspace) and runs
//! built-in commands.  Programs are not started from here yet: that needs
//! `control`, and a C library and a process model first.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use k1k_rt::file::{FileClient, Utf8DirEntry};
use k1k_rt::fsproto::{self, MAX_PATH};
use k1k_rt::netproto;
use k1k_rt::{Cap, Error, Grant, granted, heap_stats, info, log, recv, rights};

const PROMPT: &str = "k1k> ";
const MAX_LINE: usize = 512;
const CLIENT_PAGES: usize = 16;
const CAT_PREVIEW: usize = 4096;
/// A create request carries its payload in the same 16-page client buffer as
/// the path and request header.  Leave ample room for both, and refuse a
/// larger copy rather than growing the shell heap without bound.
const COPY_LIMIT: usize = 65_000;
/// How much of a file `head` and `wc` read. Both work on text, and the
/// client buffer is 16 pages, so a bounded read is what keeps the shell heap
/// from growing with the file.
const TEXT_LIMIT: usize = 16_384;
/// Bytes read from each WARP state file.
const WARP_LIMIT: usize = 4_096;
/// Pages of the shared buffer `resolve` registers with `net`.
const NET_PAGES: usize = 2;

struct Term {
    console: Cap,
    /// Where output goes while a redirected command runs: `Some` collects
    /// the text in memory, `None` writes it straight to the console.
    capture: RefCell<Option<String>>,
}

impl Term {
    fn new(console: Cap) -> Self {
        Term {
            console,
            capture: RefCell::new(None),
        }
    }

    fn put(&self, s: &str) {
        let mut capture = self.capture.borrow_mut();
        match capture.as_mut() {
            Some(buffer) => buffer.push_str(s),
            None => {
                let _ = k1k_rt::console_write(self.console, s.as_bytes());
            }
        }
    }

    fn line(&self, s: &str) {
        self.put(s);
        self.put("\n");
    }

    /// From here on everything a command prints is collected instead of being
    /// written to the console.
    fn begin_capture(&self) {
        *self.capture.borrow_mut() = Some(String::new());
    }

    /// The text collected since [`Term::begin_capture`], and back to the console.
    fn end_capture(&self) -> String {
        self.capture.borrow_mut().take().unwrap_or_default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Volume {
    Fat16,
    K1fs,
}

impl Volume {
    fn name(self) -> &'static str {
        match self {
            Volume::Fat16 => "fat16",
            Volume::K1fs => "k1fs",
        }
    }

    fn cap_name(self) -> &'static str {
        match self {
            Volume::Fat16 => "fs",
            Volume::K1fs => "k1fs",
        }
    }
}

/// A normalized path in the shell namespace and its native equivalent.
struct Resolved {
    volume: Volume,
    native: String,
    virtual_path: String,
}

struct ReadPreview {
    bytes: Vec<u8>,
    truncated: bool,
}

fn main() -> ! {
    let (Some(tty), Some(console)) = (granted("tty"), granted("console")) else {
        log!("sh needs 'tty' and 'console' in its manifest entry");
        k1k_rt::exit(1);
    };
    let fs = granted("fs");
    let k1fs = granted("k1fs");
    let net = granted("net");
    let control = granted("control");
    let term = Term::new(console);
    log!("shell online (ring 3, task {})", info().task_id);
    term.line("");
    term.line("K1K shell. Type 'help'.");
    term.put(PROMPT);

    let mut cwd = String::from("/");
    let mut env = seed_env();
    let mut line = String::new();
    loop {
        let Ok(msg) = recv(tty) else {
            k1k_rt::sleep_ms(100);
            continue;
        };
        match msg.words[0] as u8 {
            b'\n' | b'\r' => {
                term.put("\n");
                dispatch(
                    &term,
                    fs,
                    k1fs,
                    net,
                    control,
                    &mut cwd,
                    &mut env,
                    line.trim(),
                );
                line.clear();
                term.put(PROMPT);
            }
            0x08 | 0x7f => {
                if line.pop().is_some() {
                    term.put("\x08 \x08");
                }
            }
            c @ 0x20..=0x7e if line.len() < MAX_LINE => {
                line.push(c as char);
                let mut b = [0u8; 4];
                term.put((c as char).encode_utf8(&mut b));
            }
            _ => {}
        }
    }
}

/// Split a command line at its first whitespace character.  The returned rest
/// has leading whitespace removed, so commands can tolerate repeated spaces.
fn split_word(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    match line.find(|c: char| c.is_whitespace()) {
        Some(i) => (&line[..i], line[i..].trim_start()),
        None => (line, ""),
    }
}

fn two_paths(rest: &str) -> Option<(&str, &str)> {
    let (first, rest) = split_word(rest);
    let (second, extra) = split_word(rest);
    if first.is_empty() || second.is_empty() || !extra.is_empty() {
        None
    } else {
        Some((first, second))
    }
}

/// Split a trailing `> <path>` (overwrite) or `>> <path>` (append) off a
/// command line.  `None` when the line carries no redirection, so an ordinary
/// command runs exactly as before.
fn split_redirect(line: &str) -> Option<(&str, &str, bool)> {
    let bytes = line.as_bytes();
    let last = bytes.iter().rposition(|&b| b == b'>')?;
    let append = last > 0 && bytes[last - 1] == b'>';
    let op_start = if append { last - 1 } else { last };
    let target = line[last + 1..].trim();
    if target.is_empty() || target.contains('>') || target.contains(char::is_whitespace) {
        return None;
    }
    let command = line[..op_start].trim_end();
    if command.is_empty() {
        return None;
    }
    Some((command, target, append))
}

/// Run one command line, honouring a trailing `> <path>` / `>> <path>`: the
/// command's output is captured and written to that file instead of the console.
fn dispatch(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    line: &str,
) {
    let Some((command, target, append)) = split_redirect(line) else {
        pipeline(term, fs, k1fs, net, control, cwd, env, line);
        return;
    };
    // Resolved before the capture starts, so a bad path is reported on screen.
    let Some(path) = path_or_report(term, "redirect", cwd, target) else {
        return;
    };
    term.begin_capture();
    pipeline(term, fs, k1fs, net, control, cwd, env, command);
    let captured = term.end_capture();
    redirect(term, fs, k1fs, &path, append, captured.as_bytes());
}

/// Run the stages of `cmd1 | cmd2 | cmd3`.  Every stage but the last has its
/// output captured and handed to the next one as its standard input; the last
/// stage writes to the console (or to the redirection target).
fn pipeline(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    line: &str,
) {
    let stages = split_pipeline(line);
    let last = stages.len().saturating_sub(1);
    let mut input: Option<String> = None;
    for (i, stage) in stages.iter().enumerate() {
        let stage = *stage;
        if i == last {
            run(
                term,
                fs,
                k1fs,
                net,
                control,
                cwd,
                env,
                stage,
                input.as_deref(),
            );
        } else {
            term.begin_capture();
            run(
                term,
                fs,
                k1fs,
                net,
                control,
                cwd,
                env,
                stage,
                input.as_deref(),
            );
            input = Some(term.end_capture());
        }
    }
}

/// Split a command line at every unquoted `|`.
fn split_pipeline(line: &str) -> Vec<&str> {
    let mut stages: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut quoted = false;
    for (i, b) in line.bytes().enumerate() {
        match b {
            b'"' => quoted = !quoted,
            b'|' if !quoted => {
                stages.push(line[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    stages.push(line[start..].trim());
    stages
}

/// Write what a redirected command printed into its target file: `>` replaces
/// the file, `>>` appends to what is already there (and creates a missing one).
fn redirect(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    path: &Resolved,
    append: bool,
    captured: &[u8],
) {
    let name = if append { ">>" } else { ">" };
    let mut data: Vec<u8> = Vec::new();
    if append {
        let existing = with_vol(term, fs, k1fs, path.volume, |c| {
            read_up_to(c, &path.native, COPY_LIMIT)
        });
        match existing {
            Some(Ok(preview)) => {
                if preview.truncated {
                    term.line(&format!(
                        "{}: {}: file too large to append to",
                        name, path.virtual_path
                    ));
                    return;
                }
                data.extend_from_slice(&preview.bytes);
            }
            // A file that is not there yet is simply created by the append.
            Some(Err(_)) => {}
            None => return,
        }
    }
    if data.len() + captured.len() > COPY_LIMIT {
        term.line(&format!(
            "{}: {}: output too large for one create request",
            name, path.virtual_path
        ));
        return;
    }
    data.extend_from_slice(captured);
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        c.create(&path.native, &data, true)
    });
    mutation_result(term, name, &path.virtual_path, result);
}

fn run(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    line: &str,
    stdin: Option<&str>,
) {
    let (cmd, rest) = split_word(line);
    match cmd {
        "" => {}
        "help" => help(term),
        "pwd" => term.line(cwd),
        "cd" => cd(term, fs, k1fs, cwd, rest),
        "ls" => {
            let input = if rest.is_empty() { cwd.as_str() } else { rest };
            let Some(path) = path_or_report(term, "ls", cwd, input) else {
                return;
            };
            let add_k1fs = k1fs.is_some() && path.virtual_path == "/";
            let _ = with_vol(term, fs, k1fs, path.volume, |c| {
                list_dir(term, c, &path, add_k1fs)
            });
        }
        "cat" => match stdin {
            Some(text) if rest.is_empty() => {
                term.put(text);
                if !text.ends_with('\n') {
                    term.put("\n");
                }
            }
            _ => {
                let Some(path) = required_path(term, "cat", cwd, rest) else {
                    return;
                };
                cat(term, fs, k1fs, &path);
            }
        },
        "write" => write_command(term, fs, k1fs, cwd, rest),
        "touch" => {
            let Some(path) = required_path(term, "touch", cwd, rest) else {
                return;
            };
            let result = with_vol(term, fs, k1fs, path.volume, |c| {
                c.create(&path.native, b"", false)
            });
            match result {
                Some(Ok(())) | Some(Err(fsproto::EXISTS)) => {}
                Some(Err(status)) => report_status(term, "touch", &path.virtual_path, status),
                None => {}
            }
        }
        "mkdir" => {
            let Some(path) = required_path(term, "mkdir", cwd, rest) else {
                return;
            };
            let result = with_vol(term, fs, k1fs, path.volume, |c| c.mkdir(&path.native));
            mutation_result(term, "mkdir", &path.virtual_path, result);
        }
        "rm" => {
            let Some(path) = required_path(term, "rm", cwd, rest) else {
                return;
            };
            let result = with_vol(term, fs, k1fs, path.volume, |c| c.unlink(&path.native));
            mutation_result(term, "rm", &path.virtual_path, result);
        }
        "rmdir" => rmdir(term, fs, k1fs, cwd, rest),
        "mv" => mv(term, fs, k1fs, cwd, rest),
        "cp" => cp(term, fs, k1fs, cwd, rest),
        "stat" => {
            let Some(path) = required_path(term, "stat", cwd, rest) else {
                return;
            };
            let _ = with_vol(term, fs, k1fs, path.volume, |c| {
                match c.stat(&path.native) {
                    Ok(st) => {
                        let kind = if st.is_dir { "dir" } else { "file" };
                        term.line(&format!(
                            "{}: {} {} B {}",
                            path.virtual_path,
                            kind,
                            st.size,
                            path.volume.name()
                        ));
                    }
                    Err(e) => report_io(term, "stat", &path.virtual_path, e),
                }
            });
        }
        "date" => print_date(term),
        "uname" => term.line(&format!("K1K {} x86_64 K1OS", env!("CARGO_PKG_VERSION"))),
        "uptime" => {
            let ms = info().uptime_ms;
            term.line(&format!("up {}.{:03} s", ms / 1000, ms % 1000));
        }
        "mem" => {
            let h = heap_stats();
            term.line(&format!("heap: {} B in {} block(s)", h.in_use, h.live));
        }
        "ps" => ps(term),
        "free" => {
            let h = heap_stats();
            let tasks = k1k_rt::task_list();
            term.line(&format!("heap: {} B in {} block(s)", h.in_use, h.live));
            term.line(&format!("tasks: {}", tasks.len()));
        }
        "head" => match stdin {
            Some(text) if rest.is_empty() || rest.parse::<usize>().is_ok() => {
                head_text(term, text, rest.parse::<usize>().unwrap_or(10));
            }
            _ => head(term, fs, k1fs, cwd, rest),
        },
        "wc" => match stdin {
            Some(text) if rest.is_empty() => wc_text(term, text, "-"),
            _ => wc(term, fs, k1fs, cwd, rest),
        },
        "grep" => grep(term, fs, k1fs, cwd, rest, stdin),
        "tail" => tail(term, fs, k1fs, cwd, rest, stdin),
        "sort" => sort_cmd(term, fs, k1fs, cwd, rest, stdin),
        "uniq" => uniq_cmd(term, fs, k1fs, cwd, rest, stdin),
        "tee" => tee(term, fs, k1fs, cwd, rest, stdin),
        "seq" => seq_cmd(term, rest),
        "sleep" => sleep_cmd(term, rest),
        "hostname" => hostname(term, env.as_slice()),
        "hexdump" => hexdump(term, fs, k1fs, cwd, rest),
        "env" => {
            for (key, value) in env.iter() {
                term.line(&format!("{}={}", key, value));
            }
        }
        "export" => export(term, env, rest),
        "warp" => warp(term, k1fs, rest),
        "df" => df_cmd(term, fs, k1fs),
        "ifconfig" => ifconfig_cmd(term, net),
        "ss" => ss_cmd(term, net),
        "resolve" => resolve_cmd(term, net, rest),
        "run" => run_cmd(
            term,
            fs,
            k1fs,
            net,
            control,
            cwd,
            env.as_slice(),
            rest,
            false,
        ),
        "runbg" => run_cmd(
            term,
            fs,
            k1fs,
            net,
            control,
            cwd,
            env.as_slice(),
            rest,
            true,
        ),
        "kill" => kill_cmd(term, control, rest),
        "ver" => term.line(&format!(
            "K1K {} - shell, task {}",
            env!("CARGO_PKG_VERSION"),
            info().task_id
        )),
        "clear" => term.put("\x1b[2J\x1b[H"),
        "echo" => echo_cmd(term, env.as_slice(), rest),
        other => term.line(&format!("{}: not a built-in command (try 'help')", other)),
    }
}

fn help(term: &Term) {
    term.line("help                 this list");
    term.line("pwd                  print working directory");
    term.line("cd [path]            change directory (default /)");
    term.line("ls [path]            list directory (default cwd)");
    term.line("cat <path>           print a text preview (up to 4096 B)");
    term.line("write <path> <text>  create or replace a file");
    term.line("touch <path>         create an empty file if missing");
    term.line("mkdir <path>         create a directory");
    term.line("rm <path>            remove a regular file");
    term.line("rmdir <path>         remove an empty directory");
    term.line("mv <src> <dst>       rename within one volume");
    term.line("cp <src> <dst>       copy a file, including across volumes");
    term.line("stat <path>          show type, size and backing volume");
    term.line("date                 print UTC wall-clock time");
    term.line("uname                print system information");
    term.line("uptime               time since boot");
    term.line("mem                  heap of this shell");
    term.line("ps                   list the tasks the kernel reports");
    term.line("free                 heap of this shell and the task count");
    term.line("head <path> [n]      first n lines of a file (default 10)");
    term.line("wc <path>            lines, words and bytes of a file");
    term.line("warp [list|status]   WARP packages on the K1FS volume");
    term.line("df                   filesystem block usage for / and /k1fs");
    term.line("ifconfig             network interface address, MAC and RX/TX counters");
    term.line("ss                   active TCP and UDP sockets");
    term.line("resolve <host>       resolve a hostname through net");
    term.line("run <path> [args...]   run a program and wait for it");
    term.line("runbg <path> [args...] run a program in the background");
    term.line("kill <pid>           terminate a running program");
    term.line("ver                  version and task id");
    term.line("clear                clear the terminal");
    term.line("echo <text>          print text, expanding $VAR from the shell env");
    term.line("env                  print the shell environment");
    term.line("export KEY=VAL       set or replace an environment variable");
    term.line("grep [-i] [-v] [-c] <pat> [path]  filter lines: case, invert, count");
    term.line("tail [n] [path]      last n lines of a file or a pipe (default 10)");
    term.line("tail -n <n> [path]   the same with an explicit -n");
    term.line("sort [-r] [path]     sort lines, -r for reverse order");
    term.line("uniq [-c] [path]     drop repeated lines, -c counts them");
    term.line("tee [-a] <path>      copy a pipe to the console and to a file");
    term.line("seq <n> | seq <a> <b>  print numbers (at most 200)");
    term.line("sleep <ms>           pause the shell (at most 10000 ms)");
    term.line("hostname             the HOSTNAME variable, or k1os");
    term.line("hexdump <path> [n]   hex and ASCII dump (default 256 B, max 1024 B)");
    term.line("cmd1 | cmd2          pipe the output of cmd1 into cmd2");
    term.line("cmd > <path>         write the command's output to a file");
    term.line("cmd >> <path>        append the command's output to a file");
}

/// `ps`: every task the kernel is willing to name.
fn ps(term: &Term) {
    let tasks = k1k_rt::task_list();
    if tasks.is_empty() {
        term.line("ps: the kernel reported no tasks");
        return;
    }
    term.line("PID  STATE  CPU  TYPE  NAME");
    for t in &tasks {
        let state = match t.state {
            0 => "ready",
            1 => "run",
            2 => "block",
            3 => "sleep",
            _ => "dead",
        };
        let cpu = match t.cpu {
            Some(c) => format!("{}", c),
            None => String::from("-"),
        };
        term.line(&format!(
            "{:<4} {:<6} {:<4} {:<5} {}",
            t.id,
            state,
            cpu,
            if t.is_user { "user" } else { "kern" },
            t.name_str()
        ));
    }
}

/// Text of one file, or a report. Both `head` and `wc` work on this.
fn read_text(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    command: &str,
    path: &Resolved,
) -> Option<Vec<u8>> {
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        read_up_to(c, &path.native, TEXT_LIMIT)
    });
    match result {
        Some(Ok(preview)) => Some(preview.bytes),
        Some(Err(e)) => {
            report_io(term, command, &path.virtual_path, e);
            None
        }
        None => None,
    }
}

fn head(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let (name, count) = split_word(rest);
    if name.is_empty() {
        term.line("usage: head <path> [n]");
        return;
    }
    let n = if count.is_empty() {
        10
    } else {
        match count.parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                term.line("usage: head <path> [n]");
                return;
            }
        }
    };
    let Some(path) = path_or_report(term, "head", cwd, name) else {
        return;
    };
    let Some(bytes) = read_text(term, fs, k1fs, "head", &path) else {
        return;
    };
    let mut shown = 0usize;
    let mut line = String::new();
    for &b in &bytes {
        if b == b'\n' {
            term.put(&line);
            term.put("\n");
            line.clear();
            shown += 1;
            if shown >= n {
                return;
            }
        } else if (0x20..=0x7e).contains(&b) || b == b'\t' {
            line.push(b as char);
        } else {
            line.push('.');
        }
    }
    if !line.is_empty() && shown < n {
        term.line(&line);
    }
}

fn wc(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let Some(path) = required_path(term, "wc", cwd, rest) else {
        return;
    };
    let Some(bytes) = read_text(term, fs, k1fs, "wc", &path) else {
        return;
    };
    let text = String::from_utf8_lossy(&bytes);
    let lines = text.bytes().filter(|b| *b == b'\n').count()
        + usize::from(!text.is_empty() && !text.ends_with('\n'));
    let words = text.split_whitespace().count();
    term.line(&format!(
        "{} {} {} {}",
        lines,
        words,
        bytes.len(),
        path.virtual_path
    ));
}

/// One file of the WARP store on K1FS, or nothing when it is not there.
fn warp_file(client: &FileClient, path: &str) -> Option<Vec<u8>> {
    read_up_to(client, path, WARP_LIMIT).ok().map(|p| p.bytes)
}

fn warp(term: &Term, k1fs: Option<Cap>, rest: &str) {
    let mode = if rest.is_empty() { "status" } else { rest };
    if mode != "list" && mode != "status" {
        term.line("usage: warp [list|status]");
        return;
    }
    let Some(ep) = k1fs else {
        term.line("warp: no 'k1fs' capability in my manifest entry");
        return;
    };
    let mut client = match FileClient::new(ep, CLIENT_PAGES) {
        Ok(c) => c,
        Err(e) => {
            term.line(&format!("warp: cannot reach the k1fs service: {:?}", e));
            return;
        }
    };
    let active = warp_file(&client, "/warp/active");
    let pending = warp_file(&client, "/warp/pending");
    let trial = warp_file(&client, "/warp/boot-trial.txt");
    client.disconnect();
    if active.is_none() && pending.is_none() && trial.is_none() {
        term.line("warp: no packages installed");
        return;
    }
    term.line("warp: packages");
    for (label, data) in [("active", &active), ("pending", &pending)] {
        let text = data
            .as_ref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let mut any = false;
        for entry in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            term.line(&format!("  {}: {}", label, entry));
            any = true;
        }
        if !any {
            term.line(&format!("  {}: (none)", label));
        }
    }
    if let Some(bytes) = &trial {
        let text = String::from_utf8_lossy(bytes);
        for entry in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            term.line(&format!("  trial: {}", entry));
        }
    }
}

/// Ask `net` to resolve a name: register a shared buffer, say where the
/// reply goes, then send one RESOLVE.
fn net_resolve(net: Cap, host: &str) -> Option<[u8; 4]> {
    use k1k_rt::{ep_create, mem_create, mem_map, netproto, rights, send_cap};
    let mem = mem_create(NET_PAGES).ok()?;
    let buf = mem_map(mem, true).ok()?;
    let reply = ep_create().ok()?;
    send_cap(
        net,
        mem,
        rights::MAP_READ | rights::MAP_WRITE,
        netproto::REGISTER_BUF | ((NET_PAGES as u64) << 32),
    )
    .ok()?;
    send_cap(net, reply, rights::SEND, netproto::SET_REPLY).ok()?;
    let len = host.len().min(253);
    unsafe { core::ptr::copy_nonoverlapping(host.as_ptr(), buf, len) };
    k1k_rt::send(net, netproto::RESOLVE, 0, len as u64).ok()?;
    let m = k1k_rt::recv(reply).ok()?;
    (m.words[0] == netproto::STATUS_OK).then(|| (m.words[1] as u32).to_be_bytes())
}

fn resolve_cmd(term: &Term, net: Option<Cap>, rest: &str) {
    let (host, extra) = split_word(rest);
    if host.is_empty() || !extra.is_empty() {
        term.line("usage: resolve <host>");
        return;
    }
    let Some(net) = net else {
        term.line("resolve: net capability not granted");
        return;
    };
    match net_resolve(net, host) {
        Some(ip) => term.line(&format!(
            "{} -> {}.{}.{}.{}",
            host, ip[0], ip[1], ip[2], ip[3]
        )),
        None => term.line("resolve: failed"),
    }
}

fn df_cmd(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>) {
    term.line("MOUNT   TYPE   BLK   TOTAL     USED      FREE      USE%");
    for (mount, cap) in [("/", fs), ("/k1fs", k1fs)] {
        let Some(c) = cap else {
            continue;
        };
        if let Ok(mut client) = FileClient::new(c, 1) {
            if let Ok(st) = client.statfs() {
                let kind = match st.fs_kind {
                    fsproto::FS_KIND_FAT16 => "fat16",
                    fsproto::FS_KIND_K1FS => "k1fs",
                    _ => "other",
                };
                let used = st.total_blocks.saturating_sub(st.free_blocks);
                let pct = if st.total_blocks > 0 {
                    (used.saturating_mul(100)) / st.total_blocks
                } else {
                    0
                };
                term.line(&format!(
                    "{:<7} {:<6} {:<5} {:<9} {:<9} {:<9} {}%",
                    mount, kind, st.block_size, st.total_blocks, used, st.free_blocks, pct
                ));
            }
            client.disconnect();
        }
    }
}

fn ifconfig_cmd(term: &Term, net: Option<Cap>) {
    if net.is_none() {
        term.line("ifconfig: net capability not granted");
        return;
    }
    let Some(mut client) = netproto::NetClient::new() else {
        term.line("ifconfig: cannot connect to net");
        return;
    };
    match client.info() {
        Ok(i) => {
            term.line(&format!(
                "eth0: inet {}.{}.{}.{}  netmask {}.{}.{}.{}  gw {}.{}.{}.{}",
                i.ip[0],
                i.ip[1],
                i.ip[2],
                i.ip[3],
                i.mask[0],
                i.mask[1],
                i.mask[2],
                i.mask[3],
                i.gateway[0],
                i.gateway[1],
                i.gateway[2],
                i.gateway[3],
            ));
            term.line(&format!(
                "      ether {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}  dns {}.{}.{}.{}  msix {}",
                i.mac[0],
                i.mac[1],
                i.mac[2],
                i.mac[3],
                i.mac[4],
                i.mac[5],
                i.dns[0],
                i.dns[1],
                i.dns[2],
                i.dns[3],
                if i.msix_enabled != 0 { "on" } else { "off" },
            ));
            term.line(&format!(
                "      RX packets {} bytes {}   TX packets {} bytes {}",
                i.rx_packets, i.rx_bytes, i.tx_packets, i.tx_bytes
            ));
            term.line(&format!(
                "      sockets: tcp {} udp {}",
                i.tcp_active, i.udp_active
            ));
        }
        Err(_) => term.line("ifconfig: net INFO failed"),
    }
}

fn ss_cmd(term: &Term, net: Option<Cap>) {
    if net.is_none() {
        term.line("ss: net capability not granted");
        return;
    }
    let Some(mut client) = netproto::NetClient::new() else {
        term.line("ss: cannot connect to net");
        return;
    };
    let mut entries = [netproto::SockEntry::default(); 16];
    match client.socks(&mut entries) {
        Ok(n) => {
            term.line("PROTO STATE       LOCAL   REMOTE");
            for e in &entries[..n] {
                let proto = match e.proto {
                    6 => "tcp",
                    17 => "udp",
                    _ => "?",
                };
                let state = match e.state {
                    netproto::SOCK_LISTEN => "LISTEN",
                    netproto::SOCK_SYN_SENT => "SYN-SENT",
                    netproto::SOCK_SYN_RECEIVED => "SYN-RECV",
                    netproto::SOCK_ESTABLISHED => "ESTAB",
                    netproto::SOCK_FIN_WAIT => "FIN-WAIT",
                    netproto::SOCK_RESET => "RESET",
                    netproto::SOCK_BOUND => "BOUND",
                    _ => "CLOSED",
                };
                term.line(&format!(
                    "{:<5} {:<11} :{:<6} {}.{}.{}.{}:{}",
                    proto,
                    state,
                    e.local_port,
                    e.remote_ip[0],
                    e.remote_ip[1],
                    e.remote_ip[2],
                    e.remote_ip[3],
                    e.remote_port
                ));
            }
        }
        Err(_) => term.line("ss: net SOCKS failed"),
    }
}

/// `run <path> [args...]` / `runbg <path> [args...]`: load an ELF from the
/// virtual filesystem and start it as a oneshot service, passing the shell's
/// own `fs`, `k1fs`, `net` and `console` capabilities through. `run` waits for
/// the program to finish and prints its exit code; `runbg` returns at once.
fn run_cmd(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &str,
    env: &[(String, String)],
    rest: &str,
    background: bool,
) {
    let cmd_name = if background { "runbg" } else { "run" };
    let Some(ctl) = control else {
        term.line(&format!(
            "{}: no 'control' capability in my manifest entry",
            cmd_name
        ));
        return;
    };
    let (input, extra_args) = split_word(rest);
    if input.is_empty() {
        term.line(&format!("usage: {} <path> [args...]", cmd_name));
        return;
    }

    // Resolve the path; a bare name also tries /SVC/<UPPER>.ELF.
    let path = match resolve(cwd, input) {
        Ok(p) => p,
        Err(why) => {
            term.line(&format!("{}: {}", cmd_name, why));
            return;
        }
    };
    let path = if !input.contains('/') {
        let upper = input.to_uppercase();
        let convenience = format!("/SVC/{}.ELF", upper);
        match resolve(cwd, &convenience) {
            Ok(p) => p,
            Err(_) => path,
        }
    } else {
        path
    };

    let Some(ep) = (match path.volume {
        Volume::Fat16 => fs,
        Volume::K1fs => k1fs,
    }) else {
        term.line(&format!(
            "{}: no '{}' capability in my manifest entry",
            cmd_name,
            path.volume.cap_name()
        ));
        return;
    };

    let mut client = match FileClient::new(ep, CLIENT_PAGES) {
        Ok(c) => c,
        Err(e) => {
            term.line(&format!(
                "{}: cannot reach the file service: {:?}",
                cmd_name, e
            ));
            return;
        }
    };

    // Stat the file to learn its size, then read it into a fresh memory object.
    let st = match client.stat(&path.native) {
        Ok(st) => st,
        Err(e) => {
            term.line(&format!("{}: {}: {:?}", cmd_name, path.virtual_path, e));
            client.disconnect();
            return;
        }
    };
    if st.is_dir || st.size == 0 {
        term.line(&format!(
            "{}: {}: not an ELF image",
            cmd_name, path.virtual_path
        ));
        client.disconnect();
        return;
    }
    let size = st.size as usize;
    let pages = size.div_ceil(4096);
    let img_cap = match k1k_rt::mem_create(pages) {
        Ok(c) => c,
        Err(e) => {
            term.line(&format!(
                "{}: cannot allocate {} pages: {:?}",
                cmd_name, pages, e
            ));
            client.disconnect();
            return;
        }
    };
    let img_ptr = match k1k_rt::mem_map(img_cap, true) {
        Ok(p) => p,
        Err(e) => {
            term.line(&format!("{}: cannot map image: {:?}", cmd_name, e));
            client.disconnect();
            return;
        }
    };
    let file = match client.open(&path.native) {
        Ok(f) => f,
        Err(e) => {
            term.line(&format!("{}: {}: {:?}", cmd_name, path.virtual_path, e));
            client.disconnect();
            return;
        }
    };
    let dest = unsafe { core::slice::from_raw_parts_mut(img_ptr, size) };
    let mut offset = 0usize;
    let mut chunk = [0u8; 4096];
    let mut read_ok = true;
    while offset < size {
        let want = (size - offset).min(chunk.len());
        match client.read(file, offset as u64, &mut chunk[..want]) {
            Ok(0) => {
                read_ok = false;
                break;
            }
            Ok(n) => {
                dest[offset..offset + n].copy_from_slice(&chunk[..n]);
                offset += n;
            }
            Err(_) => {
                read_ok = false;
                break;
            }
        }
    }
    let _ = client.close(file);
    client.disconnect();
    if !read_ok || offset != size {
        term.line(&format!("{}: {}: read failed", cmd_name, path.virtual_path));
        return;
    }

    // Derive the service name from the file name: /SVC/CHELLO.ELF -> chello.
    let leaf = path.native.rsplit('/').next().unwrap_or(&path.native);
    let name = leaf
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(leaf)
        .to_lowercase();

    // Hand the child the capabilities the shell holds: fs, k1fs, net, console.
    // Never control or tty — a child must not be able to spawn or kill.
    let mut grants: Vec<Grant> = Vec::new();
    let mut cap_names: Vec<(&str, u32)> = Vec::new();
    if let Some(c) = fs {
        cap_names.push(("fs", grants.len() as u32));
        grants.push(Grant::with(c, rights::SEND));
    }
    if let Some(c) = k1fs {
        cap_names.push(("k1fs", grants.len() as u32));
        grants.push(Grant::with(c, rights::SEND));
    }
    if let Some(c) = net {
        cap_names.push(("net", grants.len() as u32));
        grants.push(Grant::with(c, rights::SEND));
    }
    if let Some(c) = granted("console") {
        cap_names.push(("console", grants.len() as u32));
        grants.push(Grant::with(c, rights::MAP_WRITE));
    }

    // Launch arguments: argv0=/args= for the C library's argv, then the caps
    // mapping and the oneshot flag the kernel reads.
    let mut args = String::new();
    args.push_str("argv0=");
    args.push_str(&path.virtual_path);
    args.push('\n');
    if !extra_args.is_empty() {
        args.push_str("args=");
        args.push_str(extra_args);
        args.push('\n');
    }
    for (key, value) in env {
        args.push_str("env=");
        args.push_str(key);
        args.push('=');
        args.push_str(value);
        args.push('\n');
    }
    args.push_str("caps=");
    for (i, (n, slot)) in cap_names.iter().enumerate() {
        if i > 0 {
            args.push(',');
        }
        args.push_str(n);
        args.push('=');
        args.push_str(&format!("{}", slot));
    }
    args.push_str("\noneshot=1");

    match k1k_rt::spawn_with(ctl, img_cap, size, &name, &grants, &args) {
        Ok(pid) => {
            if background {
                term.line(&format!("started {} as pid {}", name, pid));
            } else {
                match k1k_rt::wait_task(pid, false) {
                    Ok(code) => {
                        term.line(&format!("run: {} (pid {}) exited with {}", name, pid, code))
                    }
                    Err(e) => term.line(&format!(
                        "run: {} (pid {}): wait failed: {:?}",
                        name, pid, e
                    )),
                }
            }
        }
        Err(e) => term.line(&format!("{}: spawn failed: {:?}", cmd_name, e)),
    }
}

/// `kill <pid>`: terminate a running user task through the control capability.
fn kill_cmd(term: &Term, control: Option<Cap>, rest: &str) {
    let (pid_str, extra) = split_word(rest);
    if pid_str.is_empty() || !extra.is_empty() {
        term.line("usage: kill <pid>");
        return;
    }
    let Some(ctl) = control else {
        term.line("kill: no 'control' capability in my manifest entry");
        return;
    };
    let pid = match pid_str.parse::<u32>() {
        Ok(p) => p,
        Err(_) => {
            term.line(&format!("kill: '{}': not a number", pid_str));
            return;
        }
    };
    match k1k_rt::kill_task(ctl, pid) {
        Ok(()) => term.line(&format!("killed pid {}", pid)),
        Err(Error::Perm) => term.line(&format!("kill: pid {}: not permitted", pid)),
        Err(Error::Inval) => term.line(&format!("kill: pid {}: no such task", pid)),
        Err(e) => term.line(&format!("kill: pid {}: {:?}", pid, e)),
    }
}

fn required_path<'a>(term: &Term, command: &str, cwd: &str, rest: &'a str) -> Option<Resolved> {
    if rest.is_empty() {
        term.line(&format!("usage: {} <path>", command));
        return None;
    }
    path_or_report(term, command, cwd, rest)
}

fn path_or_report(term: &Term, command: &str, cwd: &str, input: &str) -> Option<Resolved> {
    match resolve(cwd, input) {
        Ok(path) => Some(path),
        Err(why) => {
            term.line(&format!("{}: {}", command, why));
            None
        }
    }
}

/// Resolve `.` and `..` in the virtual namespace, then strip the `/k1fs`
/// mount prefix for the native K1FS request.  `..` at `/` is deliberately
/// clamped, and a relative path is always based on the current directory.
fn resolve(cwd: &str, input: &str) -> Result<Resolved, &'static str> {
    let mut combined = String::new();
    if input.is_empty() {
        combined.push_str(cwd);
    } else if input.starts_with('/') {
        combined.push_str(input);
    } else {
        combined.push_str(cwd);
        if !combined.ends_with('/') {
            combined.push('/');
        }
        combined.push_str(input);
    }

    let mut components: Vec<&str> = Vec::new();
    for component in combined.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            _ => components.push(component),
        }
    }

    let mut virtual_path = String::from("/");
    for (i, component) in components.iter().enumerate() {
        if i > 0 {
            virtual_path.push('/');
        }
        virtual_path.push_str(component);
    }

    let volume = if virtual_path == "/k1fs" || virtual_path.starts_with("/k1fs/") {
        Volume::K1fs
    } else {
        Volume::Fat16
    };
    let native = match volume {
        Volume::Fat16 => virtual_path.clone(),
        Volume::K1fs if virtual_path == "/k1fs" => String::from("/"),
        Volume::K1fs => {
            let mut path = String::from("/");
            if let Some(rest) = virtual_path.strip_prefix("/k1fs/") {
                path.push_str(rest);
            }
            path
        }
    };
    if native.len() > MAX_PATH {
        return Err("path too long");
    }
    Ok(Resolved {
        volume,
        native,
        virtual_path,
    })
}

fn cd(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &mut String, rest: &str) {
    let input = if rest.is_empty() { "/" } else { rest };
    let Some(path) = path_or_report(term, "cd", cwd, input) else {
        return;
    };
    let valid = with_vol(term, fs, k1fs, path.volume, |c| {
        match c.stat(&path.native) {
            Ok(st) if st.is_dir => true,
            Ok(_) => {
                term.line(&format!("cd: {}: not a directory", path.virtual_path));
                false
            }
            Err(e) => {
                report_io(term, "cd", &path.virtual_path, e);
                false
            }
        }
    });
    if valid == Some(true) {
        cwd.clear();
        cwd.push_str(&path.virtual_path);
    }
}

/// A connection to one file service for the length of one operation.  The
/// servers take one client at a time, so a shell that kept its connection
/// would keep every other service out.
fn with_vol<T>(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    volume: Volume,
    f: impl FnOnce(&FileClient) -> T,
) -> Option<T> {
    let ep = match volume {
        Volume::Fat16 => fs,
        Volume::K1fs => k1fs,
    };
    let Some(ep) = ep else {
        term.line(&format!(
            "no '{}' capability in my manifest entry",
            volume.cap_name()
        ));
        return None;
    };
    match FileClient::new(ep, CLIENT_PAGES) {
        Ok(mut client) => {
            let result = f(&client);
            client.disconnect();
            Some(result)
        }
        Err(e) => {
            term.line(&format!(
                "cannot reach the {} service: {:?}",
                volume.cap_name(),
                e
            ));
            None
        }
    }
}

fn list_dir(term: &Term, client: &FileClient, path: &Resolved, add_k1fs: bool) {
    match client.list_utf8(&path.native) {
        Ok(mut entries) => {
            if add_k1fs {
                entries.push(Utf8DirEntry {
                    name: String::from("k1fs"),
                    is_dir: true,
                    size: 0,
                });
            }
            entries.sort_unstable_by(|a, b| a.name.as_str().cmp(b.name.as_str()));
            if entries.is_empty() {
                term.line("(empty)");
            }
            for entry in &entries {
                if entry.is_dir {
                    let name = format!("{}/", entry.name);
                    term.line(&format!("{:<14}", name));
                } else {
                    term.line(&format!("{:<14}{} B", entry.name, entry.size));
                }
            }
        }
        Err(status) => report_status(term, "ls", &path.virtual_path, status),
    }
}

/// Read at most `limit + 1` bytes, closing the handle on every path.  The
/// extra byte lets callers distinguish an exact-limit file from a truncated
/// one without reading an unbounded file into the shell heap.
fn read_up_to(client: &FileClient, path: &str, limit: usize) -> Result<ReadPreview, Error> {
    let file = client.open(path)?;
    let read_limit = limit.saturating_add(1);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut offset = 0u64;
    let mut failure = None;
    while bytes.len() < read_limit {
        let want = (read_limit - bytes.len()).min(chunk.len());
        match client.read(file, offset, &mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => {
                bytes.extend_from_slice(&chunk[..n]);
                offset = offset.saturating_add(n as u64);
            }
            Err(e) => {
                failure = Some(e);
                break;
            }
        }
    }
    let _ = client.close(file);
    if let Some(e) = failure {
        return Err(e);
    }
    let truncated = bytes.len() > limit;
    if truncated {
        bytes.truncate(limit);
    }
    Ok(ReadPreview { bytes, truncated })
}

fn cat(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, path: &Resolved) {
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        read_up_to(c, &path.native, CAT_PREVIEW)
    });
    let Some(result) = result else {
        return;
    };
    match result {
        Ok(preview) => {
            let mut shown = String::new();
            for &b in &preview.bytes {
                shown.push(if b == b'\n' || (0x20..=0x7e).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            }
            term.put(&shown);
            if !shown.ends_with('\n') {
                term.put("\n");
            }
            if preview.truncated {
                term.line("... (preview truncated)");
            }
        }
        Err(e) => report_io(term, "cat", &path.virtual_path, e),
    }
}

fn write_command(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let (name, text) = split_word(rest);
    if name.is_empty() || text.is_empty() {
        term.line("usage: write <path> <text>");
        return;
    }
    let Some(path) = path_or_report(term, "write", cwd, name) else {
        return;
    };
    let mut data = Vec::new();
    data.extend_from_slice(text.as_bytes());
    data.push(b'\n');
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        c.create(&path.native, &data, true)
    });
    mutation_result(term, "write", &path.virtual_path, result);
}

fn rmdir(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let Some(path) = required_path(term, "rmdir", cwd, rest) else {
        return;
    };
    if path.volume == Volume::Fat16 {
        // FAT16 has no RMDIR operation.  Stat first so a file still gets a
        // useful NOTDIR answer instead of being reported as an empty dir.
        let result = with_vol(term, fs, k1fs, path.volume, |c| c.stat(&path.native));
        match result {
            Some(Ok(st)) if !st.is_dir => {
                term.line(&format!("rmdir: {}: not a directory", path.virtual_path));
            }
            Some(Ok(_)) => term.line(&format!(
                "rmdir: {}: not supported on fat16",
                path.virtual_path
            )),
            Some(Err(e)) => report_io(term, "rmdir", &path.virtual_path, e),
            None => {}
        }
        return;
    }
    let result = with_vol(term, fs, k1fs, path.volume, |c| c.rmdir(&path.native));
    match result {
        Some(Ok(())) => {}
        Some(Err(fsproto::NOTEMPTY)) => {
            term.line(&format!(
                "rmdir: {}: directory not empty",
                path.virtual_path
            ));
        }
        Some(Err(fsproto::NOTDIR)) => {
            term.line(&format!("rmdir: {}: not a directory", path.virtual_path));
        }
        Some(Err(fsproto::INVAL)) => {
            term.line(&format!(
                "rmdir: {}: cannot remove the root",
                path.virtual_path
            ));
        }
        Some(Err(status)) => report_status(term, "rmdir", &path.virtual_path, status),
        None => {}
    }
}

fn mv(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let Some((source, destination)) = two_paths(rest) else {
        term.line("usage: mv <src> <dst>");
        return;
    };
    let Some(source) = path_or_report(term, "mv", cwd, source) else {
        return;
    };
    let Some(destination) = path_or_report(term, "mv", cwd, destination) else {
        return;
    };
    if source.volume != destination.volume {
        term.line(&format!(
            "mv: cross-volume move from {} to {} is not supported (use cp)",
            source.volume.name(),
            destination.volume.name()
        ));
        return;
    }
    let result = with_vol(term, fs, k1fs, source.volume, |c| {
        c.rename(&source.native, &destination.native)
    });
    mutation_result(term, "mv", &source.virtual_path, result);
}

fn cp(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let Some((source, destination)) = two_paths(rest) else {
        term.line("usage: cp <src> <dst>");
        return;
    };
    let Some(source) = path_or_report(term, "cp", cwd, source) else {
        return;
    };
    let Some(destination) = path_or_report(term, "cp", cwd, destination) else {
        return;
    };
    let result = with_vol(term, fs, k1fs, source.volume, |c| {
        read_up_to(c, &source.native, COPY_LIMIT)
    });
    let Some(result) = result else {
        return;
    };
    let preview = match result {
        Ok(preview) => preview,
        Err(e) => {
            report_io(term, "cp", &source.virtual_path, e);
            return;
        }
    };
    if preview.truncated {
        term.line(&format!(
            "cp: {}: file too large for one create request",
            source.virtual_path
        ));
        return;
    }
    let result = with_vol(term, fs, k1fs, destination.volume, |c| {
        c.create(&destination.native, &preview.bytes, true)
    });
    mutation_result(term, "cp", &destination.virtual_path, result);
}

fn mutation_result(term: &Term, command: &str, path: &str, result: Option<Result<(), u64>>) {
    match result {
        Some(Ok(())) => {}
        Some(Err(status)) => report_status(term, command, path, status),
        None => {}
    }
}

fn report_status(term: &Term, command: &str, path: &str, status: u64) {
    term.line(&format!(
        "{}: {}: {}",
        command,
        path,
        fsproto::status_name(status)
    ));
}

fn report_io(term: &Term, command: &str, path: &str, error: Error) {
    term.line(&format!("{}: {}: {:?}", command, path, error));
}

/// Civil date from days since 1970-01-01, using the proleptic Gregorian
/// calendar (Howard Hinnant's civil-from-days algorithm).  i128 keeps the
/// intermediate era calculations safe for every u64 Unix timestamp.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days as i128 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year as u64, month as u64, day as u64)
}

fn print_date(term: &Term) {
    let seconds = k1k_rt::clock_realtime();
    let days = seconds / 86_400;
    let within_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = within_day / 3_600;
    let minute = (within_day % 3_600) / 60;
    let second = within_day % 60;
    term.line(&format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        year, month, day, hour, minute, second
    ));
}

k1k_rt::main!(main);

/// Bytes `hexdump` shows when no count is given, and the most it will read.
const HEXDUMP_DEFAULT: usize = 256;
const HEXDUMP_MAX: usize = 1024;

/// The environment every shell starts with.
fn seed_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    env.push((String::from("PATH"), String::from("/SVC")));
    env.push((String::from("OS"), String::from("K1OS")));
    env.push((String::from("SHELL"), String::from("/SVC/SH.ELF")));
    env
}

/// `export KEY=VAL`: set a variable, or replace the value of one that is
/// already set.
fn export(term: &Term, env: &mut Vec<(String, String)>, rest: &str) {
    let (assignment, extra) = split_word(rest);
    if assignment.is_empty() || !extra.is_empty() {
        term.line("usage: export KEY=VAL");
        return;
    }
    let Some((key, value)) = assignment.split_once('=') else {
        term.line("usage: export KEY=VAL");
        return;
    };
    let key = key.trim();
    if key.is_empty() {
        term.line("usage: export KEY=VAL");
        return;
    }
    for entry in env.iter_mut() {
        if entry.0 == key {
            entry.1 = String::from(value);
            return;
        }
    }
    env.push((String::from(key), String::from(value)));
}

/// `grep [-i] [-v] [-c] <pattern> [path]`: the lines that contain
/// `pattern` (a plain substring), from a file or from the pipe feeding the
/// command.  `-i` ignores case, `-v` keeps the lines that do not match and
/// `-c` prints only how many lines matched.
fn grep(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    rest: &str,
    stdin: Option<&str>,
) {
    let mut ignore_case = false;
    let mut invert = false;
    let mut count_only = false;
    let mut args = rest;
    loop {
        let (first, after) = split_word(args);
        match first {
            "-i" => ignore_case = true,
            "-v" => invert = true,
            "-c" => count_only = true,
            _ => break,
        }
        args = after;
        if args.is_empty() {
            break;
        }
    }
    let (pattern, path_arg) = split_word(args);
    if pattern.is_empty() || (path_arg.is_empty() && stdin.is_none()) {
        term.line("usage: grep [-i] [-v] [-c] <pattern> [path]");
        return;
    }
    let Some(text) = text_source(term, fs, k1fs, cwd, "grep", path_arg, stdin) else {
        return;
    };
    let needle = if ignore_case {
        pattern.to_lowercase()
    } else {
        String::from(pattern)
    };
    let mut matches = 0usize;
    for line in text.lines() {
        let hay = if ignore_case {
            line.to_lowercase()
        } else {
            String::from(line)
        };
        if hay.contains(&needle) != invert {
            matches += 1;
            if !count_only {
                term.line(line);
            }
        }
    }
    if count_only {
        term.line(&format!("{}", matches));
    }
}

/// `hexdump <path> [bytes]`: sixteen bytes per line, hex on the left and the
/// printable ASCII on the right.
fn hexdump(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let (name, count) = split_word(rest);
    if name.is_empty() {
        term.line("usage: hexdump <path> [bytes]");
        return;
    }
    let limit = if count.is_empty() {
        HEXDUMP_DEFAULT
    } else {
        match count.parse::<usize>() {
            Ok(n) => n.min(HEXDUMP_MAX),
            Err(_) => {
                term.line("usage: hexdump <path> [bytes]");
                return;
            }
        }
    };
    let Some(path) = path_or_report(term, "hexdump", cwd, name) else {
        return;
    };
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        read_up_to(c, &path.native, limit)
    });
    let Some(result) = result else {
        return;
    };
    let preview = match result {
        Ok(preview) => preview,
        Err(e) => {
            report_io(term, "hexdump", &path.virtual_path, e);
            return;
        }
    };
    let bytes = &preview.bytes;
    let mut offset = 0usize;
    while offset < bytes.len() {
        let end = (offset + 16).min(bytes.len());
        let chunk = &bytes[offset..end];
        let mut hex = String::new();
        let mut ascii = String::new();
        for b in chunk {
            hex.push_str(&format!("{:02x} ", b));
            ascii.push(if (0x20..=0x7e).contains(b) {
                *b as char
            } else {
                '.'
            });
        }
        term.line(&format!("{:08x}  {:<48}|{}|", offset, hex, ascii));
        offset = end;
    }
}

/// The first `n` lines of a pipe's text.
fn head_text(term: &Term, text: &str, n: usize) {
    let mut shown = 0usize;
    for line in text.lines() {
        if shown >= n {
            break;
        }
        term.line(line);
        shown += 1;
    }
}

/// Lines, words and bytes of a pipe's text.
fn wc_text(term: &Term, text: &str, label: &str) {
    let lines = text.bytes().filter(|b| *b == b'\n').count()
        + usize::from(!text.is_empty() && !text.ends_with('\n'));
    let words = text.split_whitespace().count();
    term.line(&format!("{} {} {} {}", lines, words, text.len(), label));
}

/// The most numbers `seq` prints, and the longest `sleep` in milliseconds.
const SEQ_MAX: i64 = 200;
const SLEEP_MAX_MS: u64 = 10_000;

/// Text for a filter command: the pipe feeding it when no path is given, or
/// the named file read up to `TEXT_LIMIT`.
fn text_source(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    command: &str,
    path_arg: &str,
    stdin: Option<&str>,
) -> Option<String> {
    if path_arg.is_empty() {
        return Some(String::from(stdin.unwrap_or("")));
    }
    let path = path_or_report(term, command, cwd, path_arg)?;
    let bytes = read_text(term, fs, k1fs, command, &path)?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// `tail [n] [path]` / `tail -n <count> [path]`: the last `n` lines
/// (default 10) of a file or of the pipe feeding the command.
fn tail(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    rest: &str,
    stdin: Option<&str>,
) {
    let (first, after) = split_word(rest);
    let (n, args) = if first == "-n" {
        let (count, after_count) = split_word(after);
        match count.parse::<usize>() {
            Ok(n) => (n, after_count),
            Err(_) => {
                term.line("usage: tail [-n <count>] [path]");
                return;
            }
        }
    } else if let Ok(n) = first.parse::<usize>() {
        (n, after)
    } else {
        (10, rest)
    };
    let (path_arg, extra) = split_word(args);
    if !extra.is_empty() || (path_arg.is_empty() && stdin.is_none()) {
        term.line("usage: tail [-n <count>] [path]");
        return;
    }
    let Some(text) = text_source(term, fs, k1fs, cwd, "tail", path_arg, stdin) else {
        return;
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    for line in &lines[start..] {
        term.line(line);
    }
}

/// `sort [-r] [path]`: the lines of a file or of the pipe feeding the
/// command in ascending order, or descending with `-r`.
fn sort_cmd(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    rest: &str,
    stdin: Option<&str>,
) {
    let (first, after) = split_word(rest);
    let (reverse, args) = if first == "-r" {
        (true, after)
    } else {
        (false, rest)
    };
    let (path_arg, extra) = split_word(args);
    if !extra.is_empty() || (path_arg.is_empty() && stdin.is_none()) {
        term.line("usage: sort [-r] [path]");
        return;
    }
    let Some(text) = text_source(term, fs, k1fs, cwd, "sort", path_arg, stdin) else {
        return;
    };
    let mut lines: Vec<&str> = text.lines().collect();
    lines.sort_unstable();
    if reverse {
        lines.reverse();
    }
    for line in lines {
        term.line(line);
    }
}

/// `uniq [-c] [path]`: the lines of a file or of the pipe feeding the
/// command with runs of equal neighbours collapsed; `-c` prefixes each line
/// with how many times it was repeated.
fn uniq_cmd(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    rest: &str,
    stdin: Option<&str>,
) {
    let (first, after) = split_word(rest);
    let (counted, args) = if first == "-c" {
        (true, after)
    } else {
        (false, rest)
    };
    let (path_arg, extra) = split_word(args);
    if !extra.is_empty() || (path_arg.is_empty() && stdin.is_none()) {
        term.line("usage: uniq [-c] [path]");
        return;
    }
    let Some(text) = text_source(term, fs, k1fs, cwd, "uniq", path_arg, stdin) else {
        return;
    };
    let mut previous: Option<&str> = None;
    let mut repeats = 0usize;
    for line in text.lines() {
        match previous {
            Some(p) if p == line => repeats += 1,
            Some(p) => {
                uniq_line(term, counted, repeats, p);
                previous = Some(line);
                repeats = 1;
            }
            None => {
                previous = Some(line);
                repeats = 1;
            }
        }
    }
    if let Some(p) = previous {
        uniq_line(term, counted, repeats, p);
    }
}

fn uniq_line(term: &Term, counted: bool, repeats: usize, line: &str) {
    if counted {
        term.line(&format!("{} {}", repeats, line));
    } else {
        term.line(line);
    }
}

/// `tee [-a] <path>`: copy the pipe feeding the command to the console and
/// to a file; `-a` appends instead of replacing.
fn tee(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    rest: &str,
    stdin: Option<&str>,
) {
    let (first, after) = split_word(rest);
    let (append, args) = if first == "-a" {
        (true, after)
    } else {
        (false, rest)
    };
    let (name, extra) = split_word(args);
    if name.is_empty() || !extra.is_empty() {
        term.line("usage: tee [-a] <path>");
        return;
    }
    let Some(text) = stdin else {
        term.line("tee: needs a pipe as its input");
        return;
    };
    let Some(path) = path_or_report(term, "tee", cwd, name) else {
        return;
    };
    term.put(text);
    if !text.ends_with('\n') {
        term.put("\n");
    }
    redirect(term, fs, k1fs, &path, append, text.as_bytes());
}

/// `seq <n>` (1..=n) or `seq <a> <b>` (a..=b), at most `SEQ_MAX` numbers.
fn seq_cmd(term: &Term, rest: &str) {
    let (first, after) = split_word(rest);
    let (second, extra) = split_word(after);
    if first.is_empty() || !extra.is_empty() {
        term.line("usage: seq <n> | seq <a> <b>");
        return;
    }
    let (from, to) = match (first.parse::<i64>(), second.parse::<i64>()) {
        (Ok(to), _) if second.is_empty() => (1i64, to),
        (Ok(from), Ok(to)) => (from, to),
        _ => {
            term.line("usage: seq <n> | seq <a> <b>");
            return;
        }
    };
    if to < from {
        return;
    }
    let count = to.saturating_sub(from).saturating_add(1);
    if count > SEQ_MAX {
        term.line(&format!("seq: at most {} numbers", SEQ_MAX));
        return;
    }
    let mut n = from;
    while n <= to {
        term.line(&format!("{}", n));
        n += 1;
    }
}

/// `sleep <ms>`: pause the shell, bounded so a command cannot stall it.
fn sleep_cmd(term: &Term, rest: &str) {
    let (arg, extra) = split_word(rest);
    if arg.is_empty() || !extra.is_empty() {
        term.line("usage: sleep <ms>");
        return;
    }
    match arg.parse::<u64>() {
        Ok(ms) if ms <= SLEEP_MAX_MS => k1k_rt::sleep_ms(ms),
        Ok(_) => term.line(&format!("sleep: at most {} ms", SLEEP_MAX_MS)),
        Err(_) => term.line("usage: sleep <ms>"),
    }
}

/// `hostname`: the HOSTNAME variable, or `k1os` when it is not set.
fn hostname(term: &Term, env: &[(String, String)]) {
    let name = env
        .iter()
        .find(|(key, _)| key.as_str() == "HOSTNAME")
        .map(|(_, value)| value.as_str())
        .unwrap_or("k1os");
    term.line(name);
}

/// `echo <text>`: print text, expanding `$VAR` from the shell environment.
fn echo_cmd(term: &Term, env: &[(String, String)], rest: &str) {
    term.line(&expand_vars(env, rest));
}

/// Replace every `$NAME` in `text` with the value of that shell variable;
/// an unset variable expands to nothing.
fn expand_vars(env: &[(String, String)], text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let mut name = String::new();
        while let Some(&next) = chars.peek() {
            if next == '_' || next.is_ascii_alphanumeric() {
                name.push(next);
                chars.next();
            } else {
                break;
            }
        }
        if name.is_empty() {
            out.push('$');
            continue;
        }
        if let Some((_, value)) = env.iter().find(|(key, _)| key.as_str() == name) {
            out.push_str(value);
        }
    }
    out
}
