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
use core::cell::{Cell, RefCell};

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
    /// Whether the command that is running has reported something that went
    /// wrong.  Every built-in prints its own diagnostics, so this is what
    /// turns "it said so" into a non-zero exit status.
    failed: Cell<bool>,
    /// The exit status of the last command, which `$?` expands to.
    status: Cell<i32>,
}

impl Term {
    fn new(console: Cap) -> Self {
        Term {
            console,
            capture: RefCell::new(None),
            failed: Cell::new(false),
            status: Cell::new(0),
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

    /// Print a diagnostic and remember that the command failed.
    fn error(&self, s: &str) {
        self.failed.set(true);
        self.line(s);
    }

    /// Start a command with a clean slate.
    fn clear_failure(&self) {
        self.failed.set(false);
    }

    /// Record the exit status of the command that just ran, so `$?` and the
    /// next command of a list see it.
    fn finish(&self, status: i32) -> i32 {
        self.status.set(status);
        status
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
                let _ = dispatch(
                    &term,
                    fs,
                    k1fs,
                    net,
                    control,
                    &mut cwd,
                    &mut env,
                    line.trim(),
                    0,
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

/// Run one command line: a # comment is dropped, then the ; / && / ||
/// list is walked.  Returns the exit status of the last command that ran.
fn dispatch(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    line: &str,
    depth: usize,
) -> i32 {
    let line = strip_comment(line).trim();
    if line.is_empty() {
        return 0;
    }
    list(term, fs, k1fs, net, control, cwd, env, line, depth)
}

/// The commands of a list such as "a ; b && c || d", run left to right.  &&
/// runs the next command only when the previous one succeeded, || only when
/// it failed, and ; always runs it.  The status of the list is that of the
/// last command that actually ran.
fn list(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    line: &str,
    depth: usize,
) -> i32 {
    let mut status = 0;
    let mut pending: Option<Op> = None;
    for (command, next_op) in split_list(line) {
        let command = command.trim();
        if !command.is_empty() {
            let skip = match pending {
                Some(Op::And) => status != 0,
                Some(Op::Or) => status == 0,
                Some(Op::Semi) | None => false,
            };
            if !skip {
                status = redirected(term, fs, k1fs, net, control, cwd, env, command, depth);
            }
        }
        pending = next_op;
    }
    status
}

/// Run one command of a list, honouring a trailing > <path> or >> <path>: the
/// command's output is captured and written to that file instead of the
/// console.
fn redirected(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    line: &str,
    depth: usize,
) -> i32 {
    let Some((command, target, append)) = split_redirect(line) else {
        return pipeline(term, fs, k1fs, net, control, cwd, env, line, depth);
    };
    // Resolved before the capture starts, so a bad path is reported on screen.
    let Some(path) = path_or_report(term, "redirect", cwd, target) else {
        return term.finish(1);
    };
    term.begin_capture();
    let status = pipeline(term, fs, k1fs, net, control, cwd, env, command, depth);
    let captured = term.end_capture();
    if !redirect(term, fs, k1fs, &path, append, captured.as_bytes()) {
        return term.finish(1);
    }
    status
}

/// Run the stages of a pipeline.  Every stage but the last has its output
/// captured and handed to the next one as its standard input; the last stage
/// writes to the console (or to the redirection target).  The status of a
/// pipeline is that of its last stage.
fn pipeline(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    line: &str,
    depth: usize,
) -> i32 {
    let stages = split_pipeline(line);
    let last = stages.len().saturating_sub(1);
    let mut input: Option<String> = None;
    let mut status = 0;
    for (i, stage) in stages.iter().enumerate() {
        let stage = *stage;
        if i == last {
            status = run(
                term,
                fs,
                k1fs,
                net,
                control,
                cwd,
                env,
                stage,
                input.as_deref(),
                depth,
            );
        } else {
            term.begin_capture();
            let _ = run(
                term,
                fs,
                k1fs,
                net,
                control,
                cwd,
                env,
                stage,
                input.as_deref(),
                depth,
            );
            input = Some(term.end_capture());
        }
    }
    status
}

/// Split a command line at every unquoted `|`.  A double `||` has already
/// been taken apart by [`split_list`], so whatever reaches here is a pipe.
fn split_pipeline(line: &str) -> Vec<&str> {
    let mut stages: Vec<&str> = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<u8> = None;
    for (i, b) in line.bytes().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'|' => {
                    stages.push(line[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            },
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
) -> bool {
    let name = if append { ">>" } else { ">" };
    let mut data: Vec<u8> = Vec::new();
    if append {
        let existing = with_vol(term, fs, k1fs, path.volume, |c| {
            read_up_to(c, &path.native, COPY_LIMIT)
        });
        match existing {
            Some(Ok(preview)) => {
                if preview.truncated {
                    term.error(&format!(
                        "{}: {}: file too large to append to",
                        name, path.virtual_path
                    ));
                    return false;
                }
                data.extend_from_slice(&preview.bytes);
            }
            // A file that is not there yet is simply created by the append.
            Some(Err(_)) => {}
            None => return false,
        }
    }
    if data.len() + captured.len() > COPY_LIMIT {
        term.error(&format!(
            "{}: {}: output too large for one create request",
            name, path.virtual_path
        ));
        return false;
    }
    data.extend_from_slice(captured);
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        c.create(&path.native, &data, true)
    });
    mutation_result(term, name, &path.virtual_path, result)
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
    depth: usize,
) -> i32 {
    // Every argument goes through the same expansion echo always had, so a
    // variable and the last exit status mean the same thing to every built-in.
    let line = expand_vars(env.as_slice(), term.status.get(), line);
    let (cmd, rest) = split_word(&line);
    term.clear_failure();
    let mut status = 0;
    match cmd {
        "" => {}
        "help" => help(term),
        "pwd" => term.line(cwd),
        "cd" => cd(term, fs, k1fs, cwd, rest),
        "ls" => {
            let input = if rest.is_empty() { cwd.as_str() } else { rest };
            let Some(path) = path_or_report(term, "ls", cwd, input) else {
                return term.finish(1);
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
                    return term.finish(1);
                };
                cat(term, fs, k1fs, &path);
            }
        },
        "write" => write_command(term, fs, k1fs, cwd, rest),
        "touch" => {
            let Some(path) = required_path(term, "touch", cwd, rest) else {
                return term.finish(1);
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
                return term.finish(1);
            };
            let result = with_vol(term, fs, k1fs, path.volume, |c| c.mkdir(&path.native));
            mutation_result(term, "mkdir", &path.virtual_path, result);
        }
        "rm" => {
            let Some(path) = required_path(term, "rm", cwd, rest) else {
                return term.finish(1);
            };
            let result = with_vol(term, fs, k1fs, path.volume, |c| c.unlink(&path.native));
            mutation_result(term, "rm", &path.virtual_path, result);
        }
        "rmdir" => rmdir(term, fs, k1fs, cwd, rest),
        "mv" => mv(term, fs, k1fs, cwd, rest),
        "cp" => cp(term, fs, k1fs, cwd, rest),
        "stat" => {
            let Some(path) = required_path(term, "stat", cwd, rest) else {
                return term.finish(1);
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
        "find" => find(term, fs, k1fs, cwd, rest),
        "cut" => cut(term, fs, k1fs, cwd, rest, stdin),
        "tr" => tr_cmd(term, rest, stdin),
        "sha256" => sha256_cmd(term, fs, k1fs, cwd, rest),
        "which" => which(term, fs, k1fs, rest),
        "true" => {}
        "false" => status = 1,
        "test" => status = test_cmd(term, fs, k1fs, cwd, rest),
        "[" => status = bracket_cmd(term, fs, k1fs, cwd, rest),
        "diff" => status = diff_cmd(term, fs, k1fs, cwd, rest),
        "basename" => status = basename_cmd(term, rest),
        "dirname" => status = dirname_cmd(term, rest),
        "source" => status = source_cmd(term, fs, k1fs, net, control, cwd, env, rest, depth),
        "hexdump" => hexdump(term, fs, k1fs, cwd, rest),
        "env" => {
            for (key, value) in env.iter() {
                term.line(&format!("{}={}", key, value));
            }
        }
        "export" => export(term, env, rest),
        "warp" => warp(term, k1fs, rest),
        "df" => df_cmd(term, fs, k1fs),
        "dmesg" => dmesg_cmd(term, rest),
        "ifconfig" => ifconfig_cmd(term, net),
        "ss" => ss_cmd(term, net),
        "resolve" => resolve_cmd(term, net, rest),
        "run" => {
            status = run_cmd(
                term,
                fs,
                k1fs,
                net,
                control,
                cwd,
                env.as_slice(),
                rest,
                false,
            )
        }
        "runbg" => {
            status = run_cmd(
                term,
                fs,
                k1fs,
                net,
                control,
                cwd,
                env.as_slice(),
                rest,
                true,
            )
        }
        "kill" => kill_cmd(term, control, rest),
        "ver" => term.line(&format!(
            "K1K {} - shell, task {}",
            env!("CARGO_PKG_VERSION"),
            info().task_id
        )),
        "clear" => term.put("\x1b[2J\x1b[H"),
        "echo" => term.line(&split_words(rest).join(" ")),
        other => {
            term.error(&format!("{}: not a built-in command (try 'help')", other));
            status = 127;
        }
    }
    // A built-in that said something went wrong did not succeed.
    if status == 0 && term.failed.get() {
        status = 1;
    }
    term.finish(status)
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
    term.line("dmesg [n]            print the kernel log ring buffer (last n lines)");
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
    term.line("find [path]          recursive walk, at most depth 8 and 256 entries");
    term.line("cut -d <c> -f <n> [path]  print field n of each line (default -d ':')");
    term.line("tr <set1> <set2>     translate bytes, with a-z / A-Z / 0-9 ranges");
    term.line("sha256 <path>        SHA-256 of a file (up to 512 KiB)");
    term.line("which <cmd>          built-in name, or the /SVC program behind it");
    term.line("true                 do nothing and say nothing");
    term.line("false                the same, for symmetry with scripts");
    term.line("hexdump <path> [n]   hex and ASCII dump (default 256 B, max 1024 B)");
    term.line("cmd1 | cmd2          pipe the output of cmd1 into cmd2");
    term.line("cmd1 ; cmd2          run cmd2 after cmd1, whatever happened");
    term.line("cmd1 && cmd2         run cmd2 only when cmd1 succeeded");
    term.line("cmd1 || cmd2         run cmd2 only when cmd1 failed");
    term.line("$?                   the exit status of the last command");
    term.line("# ...                a comment to the end of the line");
    term.line("test <expr>          -f -d -e -z -n = != -eq -ne -lt -le -gt -ge !");
    term.line("[ <expr> ]           the same, with the closing bracket");
    term.line("diff <f1> <f2>       line diff: 0 equal, 1 differ, 2 unreadable");
    term.line("basename <path> [suffix]  the last component of a path");
    term.line("dirname <path>       the directory part of a path");
    term.line("source <file>        run the lines of a script from / or /k1fs");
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
        term.error("usage: head <path> [n]");
        return;
    }
    let n = if count.is_empty() {
        10
    } else {
        match count.parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                term.error("usage: head <path> [n]");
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
        term.error("usage: warp [list|status]");
        return;
    }
    let Some(ep) = k1fs else {
        term.error("warp: no 'k1fs' capability in my manifest entry");
        return;
    };
    let mut client = match FileClient::new(ep, CLIENT_PAGES) {
        Ok(c) => c,
        Err(e) => {
            term.error(&format!("warp: cannot reach the k1fs service: {:?}", e));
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
        term.error("usage: resolve <host>");
        return;
    }
    let Some(net) = net else {
        term.error("resolve: net capability not granted");
        return;
    };
    match net_resolve(net, host) {
        Some(ip) => term.line(&format!(
            "{} -> {}.{}.{}.{}",
            host, ip[0], ip[1], ip[2], ip[3]
        )),
        None => term.error("resolve: failed"),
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
        term.error("ifconfig: net capability not granted");
        return;
    }
    let Some(mut client) = netproto::NetClient::new() else {
        term.error("ifconfig: cannot connect to net");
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
        Err(_) => term.error("ifconfig: net INFO failed"),
    }
}

fn ss_cmd(term: &Term, net: Option<Cap>) {
    if net.is_none() {
        term.error("ss: net capability not granted");
        return;
    }
    let Some(mut client) = netproto::NetClient::new() else {
        term.error("ss: cannot connect to net");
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
        Err(_) => term.error("ss: net SOCKS failed"),
    }
}

fn dmesg_cmd(term: &Term, rest: &str) {
    let limit = if rest.is_empty() {
        None
    } else {
        match rest.trim().parse::<usize>() {
            Ok(n) => Some(n),
            Err(_) => {
                term.error("usage: dmesg [n]");
                return;
            }
        }
    };
    let mut buf = alloc::vec![0u8; 4096];
    match k1k_rt::dmesg(&mut buf) {
        Ok(n) => {
            let text = String::from_utf8_lossy(&buf[..n]);
            let lines: Vec<&str> = text.lines().collect();
            let start = match limit {
                Some(k) => lines.len().saturating_sub(k),
                None => 0,
            };
            for line in &lines[start..] {
                term.line(line.trim_end_matches('\r'));
            }
        }
        Err(_) => term.error("dmesg: syscall failed"),
    }
}

/// `run <path> [args...]` / `runbg <path> [args...]`: load an ELF from the
/// virtual filesystem and start it as a oneshot service, passing the shell's
/// own `fs`, `k1fs`, `net` and `console` capabilities through. `run` waits for
/// the program to finish, prints its exit code and reports it as the status of
/// the command; `runbg` returns at once and reports 0 once the program started.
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
) -> i32 {
    let cmd_name = if background { "runbg" } else { "run" };
    let Some(ctl) = control else {
        term.error(&format!(
            "{}: no 'control' capability in my manifest entry",
            cmd_name
        ));
        return 1;
    };
    let (input, extra_args) = split_word(rest);
    if input.is_empty() {
        term.error(&format!("usage: {} <path> [args...]", cmd_name));
        return 1;
    }

    // Resolve the path; a bare name also tries /SVC/<UPPER>.ELF.
    let path = match resolve(cwd, input) {
        Ok(p) => p,
        Err(why) => {
            term.error(&format!("{}: {}", cmd_name, why));
            return 1;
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
        term.error(&format!(
            "{}: no '{}' capability in my manifest entry",
            cmd_name,
            path.volume.cap_name()
        ));
        return 1;
    };

    let mut client = match FileClient::new(ep, CLIENT_PAGES) {
        Ok(c) => c,
        Err(e) => {
            term.error(&format!(
                "{}: cannot reach the file service: {:?}",
                cmd_name, e
            ));
            return 1;
        }
    };

    // Stat the file to learn its size, then read it into a fresh memory object.
    let st = match client.stat(&path.native) {
        Ok(st) => st,
        Err(e) => {
            term.error(&format!("{}: {}: {:?}", cmd_name, path.virtual_path, e));
            client.disconnect();
            return 1;
        }
    };
    if st.is_dir || st.size == 0 {
        term.error(&format!(
            "{}: {}: not an ELF image",
            cmd_name, path.virtual_path
        ));
        client.disconnect();
        return 1;
    }
    let size = st.size as usize;
    let pages = size.div_ceil(4096);
    let img_cap = match k1k_rt::mem_create(pages) {
        Ok(c) => c,
        Err(e) => {
            term.error(&format!(
                "{}: cannot allocate {} pages: {:?}",
                cmd_name, pages, e
            ));
            client.disconnect();
            return 1;
        }
    };
    let img_ptr = match k1k_rt::mem_map(img_cap, true) {
        Ok(p) => p,
        Err(e) => {
            term.error(&format!("{}: cannot map image: {:?}", cmd_name, e));
            client.disconnect();
            return 1;
        }
    };
    let file = match client.open(&path.native) {
        Ok(f) => f,
        Err(e) => {
            term.error(&format!("{}: {}: {:?}", cmd_name, path.virtual_path, e));
            client.disconnect();
            return 1;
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
        term.error(&format!("{}: {}: read failed", cmd_name, path.virtual_path));
        return 1;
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
                0
            } else {
                match k1k_rt::wait_task(pid, false) {
                    Ok(code) => {
                        term.line(&format!("run: {} (pid {}) exited with {}", name, pid, code));
                        // The program that ran decides the status of `run`.
                        code as i32
                    }
                    Err(e) => {
                        term.error(&format!(
                            "run: {} (pid {}): wait failed: {:?}",
                            name, pid, e
                        ));
                        1
                    }
                }
            }
        }
        Err(e) => {
            term.error(&format!("{}: spawn failed: {:?}", cmd_name, e));
            1
        }
    }
}

/// `kill <pid>`: terminate a running user task through the control capability.
fn kill_cmd(term: &Term, control: Option<Cap>, rest: &str) {
    let (pid_str, extra) = split_word(rest);
    if pid_str.is_empty() || !extra.is_empty() {
        term.error("usage: kill <pid>");
        return;
    }
    let Some(ctl) = control else {
        term.error("kill: no 'control' capability in my manifest entry");
        return;
    };
    let pid = match pid_str.parse::<u32>() {
        Ok(p) => p,
        Err(_) => {
            term.error(&format!("kill: '{}': not a number", pid_str));
            return;
        }
    };
    match k1k_rt::kill_task(ctl, pid) {
        Ok(()) => term.line(&format!("killed pid {}", pid)),
        Err(Error::Perm) => term.error(&format!("kill: pid {}: not permitted", pid)),
        Err(Error::Inval) => term.error(&format!("kill: pid {}: no such task", pid)),
        Err(e) => term.error(&format!("kill: pid {}: {:?}", pid, e)),
    }
}

fn required_path<'a>(term: &Term, command: &str, cwd: &str, rest: &'a str) -> Option<Resolved> {
    if rest.is_empty() {
        term.error(&format!("usage: {} <path>", command));
        return None;
    }
    path_or_report(term, command, cwd, rest)
}

fn path_or_report(term: &Term, command: &str, cwd: &str, input: &str) -> Option<Resolved> {
    match resolve(cwd, input) {
        Ok(path) => Some(path),
        Err(why) => {
            term.error(&format!("{}: {}", command, why));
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
                term.error(&format!("cd: {}: not a directory", path.virtual_path));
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
        term.error(&format!(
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
            term.error(&format!(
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
        term.error("usage: write <path> <text>");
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
                term.error(&format!("rmdir: {}: not a directory", path.virtual_path));
            }
            Some(Ok(_)) => term.error(&format!(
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
            term.error(&format!(
                "rmdir: {}: directory not empty",
                path.virtual_path
            ));
        }
        Some(Err(fsproto::NOTDIR)) => {
            term.error(&format!("rmdir: {}: not a directory", path.virtual_path));
        }
        Some(Err(fsproto::INVAL)) => {
            term.error(&format!(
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
        term.error("usage: mv <src> <dst>");
        return;
    };
    let Some(source) = path_or_report(term, "mv", cwd, source) else {
        return;
    };
    let Some(destination) = path_or_report(term, "mv", cwd, destination) else {
        return;
    };
    if source.volume != destination.volume {
        term.error(&format!(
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
        term.error("usage: cp <src> <dst>");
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
        term.error(&format!(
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

fn mutation_result(
    term: &Term,
    command: &str,
    path: &str,
    result: Option<Result<(), u64>>,
) -> bool {
    match result {
        Some(Ok(())) => true,
        Some(Err(status)) => {
            report_status(term, command, path, status);
            false
        }
        None => false,
    }
}

fn report_status(term: &Term, command: &str, path: &str, status: u64) {
    term.error(&format!(
        "{}: {}: {}",
        command,
        path,
        fsproto::status_name(status)
    ));
}

fn report_io(term: &Term, command: &str, path: &str, error: Error) {
    term.error(&format!("{}: {}: {:?}", command, path, error));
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
        term.error("usage: export KEY=VAL");
        return;
    }
    let Some((key, value)) = assignment.split_once('=') else {
        term.error("usage: export KEY=VAL");
        return;
    };
    let key = key.trim();
    if key.is_empty() {
        term.error("usage: export KEY=VAL");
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
        term.error("usage: grep [-i] [-v] [-c] <pattern> [path]");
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
        term.error("usage: hexdump <path> [bytes]");
        return;
    }
    let limit = if count.is_empty() {
        HEXDUMP_DEFAULT
    } else {
        match count.parse::<usize>() {
            Ok(n) => n.min(HEXDUMP_MAX),
            Err(_) => {
                term.error("usage: hexdump <path> [bytes]");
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
                term.error("usage: tail [-n <count>] [path]");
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
        term.error("usage: tail [-n <count>] [path]");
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
        term.error("usage: sort [-r] [path]");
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
        term.error("usage: uniq [-c] [path]");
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
        term.error("usage: tee [-a] <path>");
        return;
    }
    let Some(text) = stdin else {
        term.error("tee: needs a pipe as its input");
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
        term.error("usage: seq <n> | seq <a> <b>");
        return;
    }
    let (from, to) = match (first.parse::<i64>(), second.parse::<i64>()) {
        (Ok(to), _) if second.is_empty() => (1i64, to),
        (Ok(from), Ok(to)) => (from, to),
        _ => {
            term.error("usage: seq <n> | seq <a> <b>");
            return;
        }
    };
    if to < from {
        return;
    }
    let count = to.saturating_sub(from).saturating_add(1);
    if count > SEQ_MAX {
        term.error(&format!("seq: at most {} numbers", SEQ_MAX));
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
        term.error("usage: sleep <ms>");
        return;
    }
    match arg.parse::<u64>() {
        Ok(ms) if ms <= SLEEP_MAX_MS => k1k_rt::sleep_ms(ms),
        Ok(_) => term.error(&format!("sleep: at most {} ms", SLEEP_MAX_MS)),
        Err(_) => term.error("usage: sleep <ms>"),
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

/// Replace every `$NAME` in `text` with the value of that shell variable and
/// every `$?` with the exit status of the last command; an unset variable
/// expands to nothing.
fn expand_vars(env: &[(String, String)], status: i32, text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'?') {
            chars.next();
            out.push_str(&format!("{}", status));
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

/// Every name the shell answers itself.  `which` reports `builtin:` from this
/// list, so a command that exists cannot be called "not found".
const BUILTINS: &[&str] = &[
    "help", "pwd", "cd", "ls", "cat", "write", "touch", "mkdir", "rm", "rmdir", "mv", "cp", "stat",
    "date", "uname", "uptime", "mem", "ps", "free", "head", "wc", "grep", "tail", "sort", "uniq",
    "tee", "seq", "sleep", "hostname", "find", "cut", "tr", "sha256", "which", "true", "false",
    "hexdump", "env", "export", "warp", "df", "dmesg", "ifconfig", "ss", "resolve", "run", "runbg",
    "kill", "ver", "clear", "echo", "test", "[", "diff", "basename", "dirname", "source",
];

/// Bounds for `find`: a deep or wide tree must not grow the ring-3 heap.
const FIND_MAX_DEPTH: usize = 8;
const FIND_MAX_ENTRIES: usize = 256;

/// `find [path]`: every entry under `path` (default the working directory),
/// one virtual path per line, with a trailing `/` marking a directory.  Each
/// child is re-resolved as a virtual path, so one walk crosses from the FAT16
/// root into `/k1fs` when the tree does.
fn find(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let (name, extra) = split_word(rest);
    if !extra.is_empty() {
        term.error("usage: find [path]");
        return;
    }
    let input = if name.is_empty() { cwd } else { name };
    let Some(root) = path_or_report(term, "find", cwd, input) else {
        return;
    };
    let stat = with_vol(term, fs, k1fs, root.volume, |c| c.stat(&root.native));
    let Some(stat) = stat else {
        return;
    };
    let is_dir = match stat {
        Ok(st) => st.is_dir,
        Err(e) => {
            report_io(term, "find", &root.virtual_path, e);
            return;
        }
    };
    find_print(term, &root.virtual_path, is_dir);
    if !is_dir {
        return;
    }
    let mut printed = 1usize;
    find_walk(term, fs, k1fs, &root, 0, &mut printed);
}

fn find_print(term: &Term, virtual_path: &str, is_dir: bool) {
    if is_dir && virtual_path != "/" {
        term.line(&format!("{}/", virtual_path));
    } else {
        term.line(virtual_path);
    }
}

/// One directory of a `find` walk.  Returns `false` once the entry budget is
/// spent, so every caller stops instead of repeating the notice.
fn find_walk(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    dir: &Resolved,
    depth: usize,
    printed: &mut usize,
) -> bool {
    let listed = with_vol(term, fs, k1fs, dir.volume, |c| c.list_utf8(&dir.native));
    let Some(listed) = listed else {
        return true;
    };
    let mut children: Vec<(String, bool)> = match listed {
        Ok(entries) => entries
            .iter()
            .map(|e| (join_virtual(&dir.virtual_path, &e.name), e.is_dir))
            .collect(),
        Err(status) => {
            report_status(term, "find", &dir.virtual_path, status);
            return true;
        }
    };
    // `/k1fs` is the mount point of the second volume, not an entry of the
    // first: `ls /` adds it by hand, and so does the walk.
    if dir.virtual_path == "/" && k1fs.is_some() {
        children.push((String::from("/k1fs"), true));
    }
    children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for (virtual_path, is_dir) in children {
        if *printed >= FIND_MAX_ENTRIES {
            term.error(&format!("find: stopped after {} entries", FIND_MAX_ENTRIES));
            return false;
        }
        *printed += 1;
        find_print(term, &virtual_path, is_dir);
        if !is_dir || depth + 1 >= FIND_MAX_DEPTH {
            continue;
        }
        let Ok(child) = resolve("/", &virtual_path) else {
            continue;
        };
        if !find_walk(term, fs, k1fs, &child, depth + 1, printed) {
            return false;
        }
    }
    true
}

fn join_virtual(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{}", name)
    } else {
        format!("{}/{}", dir, name)
    }
}

/// The delimiter `cut` splits on unless `-d` names another.
const CUT_DEFAULT_DELIM: char = ':';

/// `cut -d <char> -f <n> [path]`: field `n` (1-based) of every line of a pipe
/// or of a file.  A line without the delimiter is printed unchanged, as POSIX
/// `cut` does; a line with fewer than `n` fields prints nothing.
fn cut(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    rest: &str,
    stdin: Option<&str>,
) {
    let usage = "usage: cut [-d <char>] -f <n> [path]";
    let mut delim = CUT_DEFAULT_DELIM;
    let mut field: Option<usize> = None;
    let mut args = rest;
    while !args.is_empty() {
        let (word, after) = split_word(args);
        if let Some(attached) = word.strip_prefix("-d") {
            let (spec, next) = option_value(attached, after);
            match single_char(spec) {
                Some(c) => delim = c,
                None => {
                    term.error(usage);
                    return;
                }
            }
            args = next;
        } else if let Some(attached) = word.strip_prefix("-f") {
            let (spec, next) = option_value(attached, after);
            match spec.parse::<usize>() {
                Ok(n) if n >= 1 => field = Some(n),
                _ => {
                    term.error(usage);
                    return;
                }
            }
            args = next;
        } else {
            break;
        }
    }
    let (path_arg, extra) = split_word(args);
    let Some(field) = field else {
        term.error(usage);
        return;
    };
    if !extra.is_empty() || (path_arg.is_empty() && stdin.is_none()) {
        term.error(usage);
        return;
    }
    let Some(text) = text_source(term, fs, k1fs, cwd, "cut", path_arg, stdin) else {
        return;
    };
    for line in text.lines() {
        if !line.contains(delim) {
            term.line(line);
            continue;
        }
        if let Some(value) = line.split(delim).nth(field - 1) {
            term.line(value);
        }
    }
}

/// The value of `-d` / `-f`, written attached (`-f2`) or as the next word
/// (`-f 2`).  Returns the value and what is left of the line.
fn option_value<'a>(attached: &'a str, rest: &'a str) -> (&'a str, &'a str) {
    if attached.is_empty() {
        split_word(rest)
    } else {
        (attached, rest)
    }
}

/// One delimiter character.  `\t` and `\n` are spelled out because a line the
/// keyboard typed cannot carry either.
fn single_char(spec: &str) -> Option<char> {
    match spec {
        "\\t" => Some('\t'),
        "\\n" => Some('\n'),
        _ => {
            let mut chars = spec.chars();
            let first = chars.next()?;
            if chars.next().is_some() {
                None
            } else {
                Some(first)
            }
        }
    }
}

/// `tr <set1> <set2>`: every byte of the pipe feeding the command that appears
/// in `<set1>` becomes the byte at the same place in `<set2>`.  A shorter
/// `<set2>` repeats its last byte, as POSIX `tr` does.
fn tr_cmd(term: &Term, rest: &str, stdin: Option<&str>) {
    let (set1, rest) = split_word(rest);
    let (set2, extra) = split_word(rest);
    if set1.is_empty() || set2.is_empty() || !extra.is_empty() {
        term.error("usage: tr <set1> <set2>");
        return;
    }
    let Some(text) = stdin else {
        term.error("tr: needs a pipe as its input");
        return;
    };
    let from = expand_set(set1);
    let to = expand_set(set2);
    if from.is_empty() || to.is_empty() {
        term.error("usage: tr <set1> <set2>");
        return;
    }
    let mut out: Vec<u8> = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        match from.iter().position(|&b| b == byte) {
            Some(i) => out.push(to[i.min(to.len() - 1)]),
            None => out.push(byte),
        }
    }
    let translated = String::from_utf8_lossy(&out);
    term.put(translated.as_ref());
    if !translated.ends_with('\n') {
        term.put("\n");
    }
}

/// `a-z` and `0-9` style ranges expanded to plain bytes, descending ones
/// (`9-0`) included; anything else is itself.
fn expand_set(spec: &str) -> Vec<u8> {
    let bytes = spec.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 2 < bytes.len() && bytes[i + 1] == b'-' {
            let (first, last) = (bytes[i], bytes[i + 2]);
            let step: i16 = if first <= last { 1 } else { -1 };
            let mut b = first as i16;
            loop {
                out.push(b as u8);
                if b == last as i16 {
                    break;
                }
                b += step;
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// The most one `sha256` run hashes.  Reading in chunks keeps the heap flat,
/// but an endless file is still not worth waiting for.
const SHA256_LIMIT: usize = 512 * 1024;
const SHA256_CHUNK: usize = 4 * 1024;

/// Why `sha256` stopped short: an I/O error, a directory, or a file past
/// [`SHA256_LIMIT`].
enum HashError {
    Io(Error),
    IsDir,
    TooLarge,
}

/// `sha256 <path>`: the FIPS 180-4 digest of a file in `sha256sum` format.
fn sha256_cmd(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) {
    let Some(path) = required_path(term, "sha256", cwd, rest) else {
        return;
    };
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        digest_file(c, &path.native)
    });
    let Some(result) = result else {
        return;
    };
    match result {
        Ok(digest) => term.line(&format!("{}  {}", hex_digest(&digest), path.virtual_path)),
        Err(HashError::IsDir) => {
            term.error(&format!("sha256: {}: is a directory", path.virtual_path))
        }
        Err(HashError::TooLarge) => term.error(&format!(
            "sha256: {}: larger than {} B",
            path.virtual_path, SHA256_LIMIT
        )),
        Err(HashError::Io(e)) => report_io(term, "sha256", &path.virtual_path, e),
    }
}

/// Hash a whole file, a chunk at a time, so `SHA256_LIMIT` bounds the work
/// rather than the shell heap.
fn digest_file(client: &FileClient, path: &str) -> Result<[u8; 32], HashError> {
    let st = client.stat(path).map_err(HashError::Io)?;
    if st.is_dir {
        return Err(HashError::IsDir);
    }
    if st.size as usize > SHA256_LIMIT {
        return Err(HashError::TooLarge);
    }
    let file = client.open(path).map_err(HashError::Io)?;
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; SHA256_CHUNK];
    let mut offset = 0u64;
    let mut failure = None;
    loop {
        match client.read(file, offset, &mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&chunk[..n]);
                offset = offset.saturating_add(n as u64);
                // A file that grew after the stat is still bounded here.
                if offset as usize > SHA256_LIMIT {
                    failure = Some(HashError::TooLarge);
                    break;
                }
            }
            Err(e) => {
                failure = Some(HashError::Io(e));
                break;
            }
        }
    }
    let _ = client.close(file);
    match failure {
        Some(e) => Err(e),
        None => Ok(hasher.finish()),
    }
}

fn hex_digest(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

/// The SHA-256 round constants of FIPS 180-4, section 4.2.2.
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 (FIPS 180-4) over a byte stream.  `no_std` and allocation-free: the
/// digest costs the shell one 64-byte block at a time, never the whole file.
struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    buffered: usize,
    length: u64,
}

impl Sha256 {
    fn new() -> Self {
        Sha256 {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            block: [0u8; 64],
            buffered: 0,
            length: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        if self.buffered > 0 {
            let want = (64 - self.buffered).min(data.len());
            self.block[self.buffered..self.buffered + want].copy_from_slice(&data[..want]);
            self.buffered += want;
            data = &data[want..];
            if self.buffered < 64 {
                return;
            }
            let block = self.block;
            self.compress(&block);
            self.buffered = 0;
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.block[..data.len()].copy_from_slice(data);
            self.buffered = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *word = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let x = w[i - 15];
            let y = w[i - 2];
            let s0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let s1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = self.state[0];
        let mut b = self.state[1];
        let mut c = self.state[2];
        let mut d = self.state[3];
        let mut e = self.state[4];
        let mut f = self.state[5];
        let mut g = self.state[6];
        let mut h = self.state[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    /// Pad with `0x80`, zeros and the 64-bit big-endian bit length, then read
    /// the state out.  The length is taken before the padding is fed through
    /// [`Sha256::update`], which counts the padding in its own total.
    fn finish(mut self) -> [u8; 32] {
        let bits = self.length.wrapping_mul(8);
        let pad_len = if self.buffered < 56 {
            56 - self.buffered
        } else {
            120 - self.buffered
        };
        let mut tail = [0u8; 72];
        tail[0] = 0x80;
        tail[pad_len..pad_len + 8].copy_from_slice(&bits.to_be_bytes());
        self.update(&tail[..pad_len + 8]);
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// `which <cmd>`: where the name would come from — a built-in, the program in
/// `/SVC`, or nowhere.
fn which(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, rest: &str) {
    let (name, extra) = split_word(rest);
    if name.is_empty() || !extra.is_empty() {
        term.error("usage: which <cmd>");
        return;
    }
    if BUILTINS.contains(&name) {
        term.line(&format!("builtin: {}", name));
        return;
    }
    // A bare name means the same convenience path `run` tries: /SVC/<NAME>.ELF.
    let candidate = if name.contains('/') {
        String::from(name)
    } else {
        format!("/SVC/{}.ELF", name.to_uppercase())
    };
    let Ok(path) = resolve("/", &candidate) else {
        term.error(&format!("{}: not found", name));
        return;
    };
    let found = with_vol(term, fs, k1fs, path.volume, |c| {
        match c.stat(&path.native) {
            Ok(st) => !st.is_dir,
            Err(_) => false,
        }
    });
    match found {
        Some(true) => term.line(&path.virtual_path),
        _ => term.error(&format!("{}: not found", name)),
    }
}

// --- shell v9: lists, exit status, test / [ / diff / basename / dirname and
// source ---

/// How deep `source` may nest before the shell refuses to go further.
const SOURCE_MAX_DEPTH: usize = 8;
/// How much of a script `source` reads into the shell heap.
const SOURCE_LIMIT: usize = 16_384;
/// How much of each file `diff` reads.
const DIFF_LIMIT: usize = 16_384;

/// The operator that joins one command of a list to the next one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `;` — the next command runs whatever happened.
    Semi,
    /// `&&` — the next command runs only when this one succeeded.
    And,
    /// `||` — the next command runs only when this one failed.
    Or,
}

/// Drop a comment: everything from the first unquoted `#` that starts a word
/// to the end of the line.  A `#` inside quotes, or inside a word such as
/// `a#b`, is ordinary text.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    for (i, &b) in bytes.iter().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => return &line[..i],
                _ => {}
            },
        }
    }
    line
}

/// Split a command line at every unquoted `;`, `&&` and `||`.  Every piece is
/// returned with the operator that followed it, so the caller can decide
/// whether the next piece runs at all.
fn split_list(line: &str) -> Vec<(&str, Option<Op>)> {
    let bytes = line.as_bytes();
    let mut pieces: Vec<(&str, Option<Op>)> = Vec::new();
    let mut start = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
                i += 1;
            }
            None => match b {
                b'"' | b'\'' => {
                    quote = Some(b);
                    i += 1;
                }
                b';' => {
                    pieces.push((&line[start..i], Some(Op::Semi)));
                    start = i + 1;
                    i += 1;
                }
                b'&' if bytes.get(i + 1) == Some(&b'&') => {
                    pieces.push((&line[start..i], Some(Op::And)));
                    start = i + 2;
                    i += 2;
                }
                b'|' if bytes.get(i + 1) == Some(&b'|') => {
                    pieces.push((&line[start..i], Some(Op::Or)));
                    start = i + 2;
                    i += 2;
                }
                _ => i += 1,
            },
        }
    }
    pieces.push((&line[start..], None));
    pieces
}

/// Split a command's arguments into words.  Single and double quotes keep a
/// run of characters together and are removed, so `test "a b" = "a b"` sees
/// two words.
fn split_words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    for c in text.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    current.push(c);
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    started = true;
                }
                c if c.is_whitespace() => {
                    if started {
                        words.push(core::mem::take(&mut current));
                        started = false;
                    }
                }
                c => {
                    current.push(c);
                    started = true;
                }
            },
        }
    }
    if started {
        words.push(current);
    }
    words
}

/// `test <expr>`: 0 when the expression holds, 1 when it does not and 2 when
/// the expression itself is malformed.
fn test_cmd(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) -> i32 {
    let words = split_words(rest);
    test_eval(term, fs, k1fs, cwd, &words)
}

/// `[ <expr> ]`: the same expression, with the closing bracket required.
fn bracket_cmd(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) -> i32 {
    let mut words = split_words(rest);
    match words.last() {
        Some(last) if last.as_str() == "]" => {
            words.pop();
        }
        _ => {
            term.error("[: missing closing ']'");
            return 2;
        }
    }
    test_eval(term, fs, k1fs, cwd, &words)
}

/// One expression: an optional `!`, then a string, a unary test or a binary
/// one.  The result is 0, 1 or 2 exactly as `test` reports it.
fn test_eval(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, words: &[String]) -> i32 {
    // A three-word expression whose middle word is a binary operator is a
    // comparison even when its first operand is a literal `!`.
    let negated = match words.len() {
        3 if is_binary_op(words[1].as_str()) => false,
        _ => words.first().map(|w| w.as_str() == "!").unwrap_or(false),
    };
    let words = if negated { &words[1..] } else { words };
    let status = match words.len() {
        // Nothing to test at all: the empty string is false.
        0 => 1,
        1 => i32::from(words[0].is_empty()),
        2 => match test_unary(term, fs, k1fs, cwd, &words[0], &words[1]) {
            Some(true) => 0,
            Some(false) => 1,
            None => return 2,
        },
        3 => match test_binary(term, &words[0], &words[1], &words[2]) {
            Some(true) => 0,
            Some(false) => 1,
            None => return 2,
        },
        _ => {
            term.error("test: too many arguments");
            return 2;
        }
    };
    if negated && status < 2 {
        1 - status
    } else {
        status
    }
}

/// `-z`, `-n`, `-e`, `-f` and `-d`.  `None` means the question could not be
/// answered: an unknown operator, a path that does not resolve, or a volume
/// the shell cannot reach.
fn test_unary(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    op: &str,
    operand: &str,
) -> Option<bool> {
    match op {
        "-z" => Some(operand.is_empty()),
        "-n" => Some(!operand.is_empty()),
        "-e" | "-f" | "-d" => {
            let path = match resolve(cwd, operand) {
                Ok(path) => path,
                Err(why) => {
                    term.error(&format!("test: {}", why));
                    return None;
                }
            };
            match with_vol(term, fs, k1fs, path.volume, |c| c.stat(&path.native)) {
                Some(Ok(st)) => Some(match op {
                    "-e" => true,
                    "-f" => !st.is_dir,
                    _ => st.is_dir,
                }),
                // A path that is not there is simply not a file.
                Some(Err(_)) => Some(false),
                None => None,
            }
        }
        _ => {
            term.error(&format!("test: unknown unary operator '{}'", op));
            None
        }
    }
}

/// `=`, `!=` and the numeric comparisons.  `None` means the expression is
/// malformed, which `test` reports as 2.
fn test_binary(term: &Term, left: &str, op: &str, right: &str) -> Option<bool> {
    match op {
        "=" | "==" => Some(left == right),
        "!=" => Some(left != right),
        "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
            let a = match left.parse::<i64>() {
                Ok(n) => n,
                Err(_) => {
                    term.error(&format!("test: {}: not a number", left));
                    return None;
                }
            };
            let b = match right.parse::<i64>() {
                Ok(n) => n,
                Err(_) => {
                    term.error(&format!("test: {}: not a number", right));
                    return None;
                }
            };
            Some(match op {
                "-eq" => a == b,
                "-ne" => a != b,
                "-lt" => a < b,
                "-le" => a <= b,
                "-gt" => a > b,
                _ => a >= b,
            })
        }
        _ => {
            term.error(&format!("test: unknown binary operator '{}'", op));
            None
        }
    }
}

/// The operators that make a three-word expression a comparison.
fn is_binary_op(op: &str) -> bool {
    matches!(
        op,
        "=" | "==" | "!=" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge"
    )
}

/// `diff <file1> <file2>`: 0 when the two files are equal line by line, 1
/// when they differ and 2 when one of them could not be read.
fn diff_cmd(term: &Term, fs: Option<Cap>, k1fs: Option<Cap>, cwd: &str, rest: &str) -> i32 {
    let words = split_words(rest);
    if words.len() != 2 {
        term.error("usage: diff <file1> <file2>");
        return 2;
    }
    let Some(left) = diff_file(term, fs, k1fs, cwd, &words[0]) else {
        return 2;
    };
    let Some(right) = diff_file(term, fs, k1fs, cwd, &words[1]) else {
        return 2;
    };
    if left == right {
        return 0;
    }
    // Trim the lines both files share at the top and at the bottom, so the
    // report is one hunk naming only the lines that actually changed.
    let mut head = 0usize;
    while head < left.len() && head < right.len() && left[head] == right[head] {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < left.len() - head
        && tail < right.len() - head
        && left[left.len() - 1 - tail] == right[right.len() - 1 - tail]
    {
        tail += 1;
    }
    let left_mid = &left[head..left.len() - tail];
    let right_mid = &right[head..right.len() - tail];
    let header = if left_mid.is_empty() {
        format!("{}a{}", head, diff_range(head + 1, head + right_mid.len()))
    } else if right_mid.is_empty() {
        format!("{}d{}", diff_range(head + 1, head + left_mid.len()), head)
    } else {
        format!(
            "{}c{}",
            diff_range(head + 1, head + left_mid.len()),
            diff_range(head + 1, head + right_mid.len())
        )
    };
    term.line(&header);
    for line in left_mid {
        term.line(&format!("< {}", line));
    }
    if !left_mid.is_empty() && !right_mid.is_empty() {
        term.line("---");
    }
    for line in right_mid {
        term.line(&format!("> {}", line));
    }
    1
}

/// Every line of one side of a `diff`, or a report.
fn diff_file(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    cwd: &str,
    name: &str,
) -> Option<Vec<String>> {
    let Some(path) = path_or_report(term, "diff", cwd, name) else {
        return None;
    };
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        read_up_to(c, &path.native, DIFF_LIMIT)
    });
    match result {
        Some(Ok(preview)) => {
            if preview.truncated {
                term.error(&format!(
                    "diff: {}: file too large to compare",
                    path.virtual_path
                ));
                return None;
            }
            let text = String::from_utf8_lossy(&preview.bytes);
            Some(text.lines().map(String::from).collect())
        }
        Some(Err(e)) => {
            report_io(term, "diff", &path.virtual_path, e);
            None
        }
        None => None,
    }
}

/// One side of a hunk header: `2` for a single line, `2,5` for a range.
fn diff_range(first: usize, last: usize) -> String {
    if first == last {
        format!("{}", first)
    } else {
        format!("{},{}", first, last)
    }
}

/// `basename <path> [suffix]`: the last component of a path, without the
/// suffix when that suffix is present and leaves something behind.
fn basename_cmd(term: &Term, rest: &str) -> i32 {
    let words = split_words(rest);
    if words.is_empty() || words.len() > 2 {
        term.error("usage: basename <path> [suffix]");
        return 2;
    }
    let mut name = basename_of(&words[0]);
    if let Some(suffix) = words.get(1) {
        if !suffix.is_empty() && name.len() > suffix.len() && name.ends_with(suffix.as_str()) {
            let cut = name.len() - suffix.len();
            name.truncate(cut);
        }
    }
    term.line(&name);
    0
}

/// The last component of a path: `a/b/` and `/a/b` both give `b`, and a path
/// made of nothing but slashes gives `/`.
fn basename_of(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.is_empty() {
            String::new()
        } else {
            String::from("/")
        };
    }
    match trimmed.rfind('/') {
        Some(i) => String::from(&trimmed[i + 1..]),
        None => String::from(trimmed),
    }
}

/// `dirname <path>`: everything before the last component.
fn dirname_cmd(term: &Term, rest: &str) -> i32 {
    let words = split_words(rest);
    if words.len() != 1 {
        term.error("usage: dirname <path>");
        return 2;
    }
    term.line(&dirname_of(&words[0]));
    0
}

/// The directory part of a path: `/usr/lib` gives `/usr`, `usr` gives `.`
/// and `/` gives `/`.
fn dirname_of(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.is_empty() {
            String::from(".")
        } else {
            String::from("/")
        };
    }
    match trimmed.rfind('/') {
        Some(i) => {
            let head = trimmed[..i].trim_end_matches('/');
            if head.is_empty() {
                String::from("/")
            } else {
                String::from(head)
            }
        }
        None => String::from("."),
    }
}

/// `source <file>`: run the lines of a script from `/` or `/k1fs` exactly as
/// if they had been typed.  The status is that of the last line that ran.
fn source_cmd(
    term: &Term,
    fs: Option<Cap>,
    k1fs: Option<Cap>,
    net: Option<Cap>,
    control: Option<Cap>,
    cwd: &mut String,
    env: &mut Vec<(String, String)>,
    rest: &str,
    depth: usize,
) -> i32 {
    let words = split_words(rest);
    if words.len() != 1 {
        term.error("usage: source <file>");
        return 2;
    }
    if depth >= SOURCE_MAX_DEPTH {
        term.error("source: too deeply nested");
        return 2;
    }
    let Some(path) = path_or_report(term, "source", cwd, &words[0]) else {
        return 2;
    };
    let result = with_vol(term, fs, k1fs, path.volume, |c| {
        read_up_to(c, &path.native, SOURCE_LIMIT)
    });
    let preview = match result {
        Some(Ok(preview)) => preview,
        Some(Err(e)) => {
            report_io(term, "source", &path.virtual_path, e);
            return 2;
        }
        None => return 2,
    };
    if preview.truncated {
        term.error(&format!("source: {}: script too large", path.virtual_path));
        return 2;
    }
    let text = String::from_utf8_lossy(&preview.bytes).into_owned();
    let mut status = 0;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        status = dispatch(term, fs, k1fs, net, control, cwd, env, line, depth + 1);
    }
    status
}
