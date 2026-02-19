use nix::fcntl::{OFlag, open};
use nix::libc::{STDIN_FILENO, STDOUT_FILENO};
use nix::sys::signal::{SigHandler, Signal, signal};
use nix::sys::stat::Mode;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{ForkResult, Pid, close, dup2, execvp, fork, getpid, pipe, setpgid, tcsetpgrp};
use std::env;
use std::ffi::CString;
use std::io::{self, Write};
use std::os::fd::AsRawFd;

struct ShellContext {
    stdin_fd: i32,
    shell_pgid: Pid,
}

fn main() {
    let shell_pid = getpid();
    let shell_pgid = shell_pid;

    let _ = setpgid(shell_pid, shell_pgid);

    // フォアグランドプロセスグループを設定
    let stdin_fd = std::io::stdin().as_raw_fd();
    let _ = tcsetpgrp(stdin_fd, shell_pgid);

    unsafe {
        signal(Signal::SIGINT, SigHandler::SigIgn).unwrap();
        signal(Signal::SIGTTOU, SigHandler::SigIgn).unwrap();
        signal(Signal::SIGTTIN, SigHandler::SigIgn).unwrap();
        signal(Signal::SIGTSTP, SigHandler::SigIgn).unwrap();
    }
    loop {
        reap_zombies();

        // prompt
        print!("mini$");
        io::stdout().flush().unwrap();

        // shell context
        let ctx = ShellContext {
            stdin_fd,
            shell_pgid,
        };

        // read line
        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_err() {
            eprintln!("read_line failed");
            continue;
        }

        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        if line == "exit" {
            break;
        }

        let (line, background) = if let Some(striped) = line.strip_suffix('&') {
            (striped.trim(), true)
        } else {
            (line, false)
        };

        if let Some((left, right)) = line.split_once('|') {
            run_pipe(ctx, left.trim(), right.trim(), background);
            continue;
        }

        if let Some((cmdline, filename)) = line.split_once(">>") {
            run_redirect_out(ctx, cmdline.trim(), filename.trim(), true, background);
            continue;
        }

        if let Some((cmdline, filename)) = line.split_once(">") {
            run_redirect_out(ctx, cmdline.trim(), filename.trim(), false, background);
            continue;
        }

        if let Some((cmdline, filename)) = line.split_once("<") {
            run_redirect_in(ctx, cmdline.trim(), filename.trim(), background);
            continue;
        }

        let mut parts = line.split_whitespace();
        let Some(cmd) = parts.next() else {
            continue;
        };
        let args: Vec<&str> = parts.collect();

        match cmd {
            "cd" => {
                let target = args.get(0).copied().unwrap_or("/");
                if let Err(e) = env::set_current_dir(target) {
                    eprintln!("cd {}: {}", target, e);
                }
            }
            _ => match unsafe { fork() } {
                Ok(ForkResult::Child) => {
                    child_setup_for_fg();
                    exec_command(cmd, &args);
                }
                Ok(ForkResult::Parent { child }) => {
                    let _ = setpgid(child, child);
                    if background {
                        eprintln!("[bg] pid={}", child);
                    } else {
                        let _ = tcsetpgrp(ctx.stdin_fd, child);
                        let _ = waitpid(child, None);
                        let _ = tcsetpgrp(ctx.stdin_fd, ctx.shell_pgid);
                    }
                }
                Err(e) => {
                    println!("fork failed:{e}");
                }
            },
        }
    }
}

fn exec_command(cmd: &str, args: &[&str]) {
    let c_cmd = CString::new(cmd).unwrap();
    let c_args: Vec<CString> = std::iter::once(cmd)
        .chain(args.iter().copied())
        .map(|s| CString::new(s).unwrap())
        .collect();

    let _ = execvp(&c_cmd, &c_args);

    // failed
    eprintln!("exec failed: {}", cmd);
    std::process::exit(1);
}

fn run_pipe(ctx: ShellContext, left: &str, right: &str, background: bool) {
    let mut l_parts = left.split_whitespace();
    let Some(l_cmd) = l_parts.next() else {
        return;
    };
    let l_args: Vec<&str> = l_parts.collect();

    let mut r_parts = right.split_whitespace();
    let Some(r_cmd) = r_parts.next() else {
        return;
    };
    let r_args: Vec<&str> = r_parts.collect();

    let (read_end, write_end) = pipe().unwrap();

    // left command
    let left_pid = match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            child_setup_for_fg();

            dup2(write_end.as_raw_fd(), STDOUT_FILENO).unwrap();
            close(write_end.as_raw_fd()).unwrap();
            close(read_end.as_raw_fd()).unwrap();

            exec_command(l_cmd, &l_args);

            // filed
            std::process::exit(127);
        }
        Ok(ForkResult::Parent { child }) => child,
        Err(e) => {
            eprintln!("fork failed(right): {}", e);
            return;
        }
    };

    // right command
    let right_pid = match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            child_setup_for_fg();

            dup2(read_end.as_raw_fd(), STDIN_FILENO).unwrap();
            close(write_end.as_raw_fd()).unwrap();
            close(read_end.as_raw_fd()).unwrap();

            exec_command(r_cmd, &r_args);

            // filed
            std::process::exit(127);
        }
        Ok(ForkResult::Parent { child }) => child,
        Err(e) => {
            eprintln!("fork failed(right): {}", e);
            return;
        }
    };

    // 同じプロセスグループに入れる
    let _ = setpgid(left_pid, left_pid);
    let _ = setpgid(right_pid, left_pid);
    if !background {
        let _ = tcsetpgrp(ctx.stdin_fd, left_pid);
    }

    let _ = close(read_end.as_raw_fd());
    let _ = close(write_end.as_raw_fd());

    let _ = waitpid(left_pid, None);
    let _ = waitpid(right_pid, None);

    if !background {
        let _ = tcsetpgrp(ctx.stdin_fd, ctx.shell_pgid);
    }
}

fn run_redirect_out(
    ctx: ShellContext,
    cmdline: &str,
    filename: &str,
    append: bool,
    background: bool,
) {
    let mut parts = cmdline.split_whitespace();
    let Some(cmd) = parts.next() else {
        return;
    };
    let args: Vec<&str> = parts.collect();

    let flags = if append {
        OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_APPEND
    } else {
        OFlag::O_CREAT | OFlag::O_WRONLY | OFlag::O_TRUNC
    };

    let pid = match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            child_setup_for_fg();

            let fd = open(filename, flags, Mode::from_bits_truncate(0o644)).unwrap();
            dup2(fd, STDOUT_FILENO).unwrap();
            close(fd).unwrap();

            exec_command(cmd, &args);

            // filed
            std::process::exit(127);
        }
        Ok(ForkResult::Parent { child }) => child,
        Err(e) => {
            eprintln!("fork failed: {}", e);
            return;
        }
    };
    let _ = setpgid(pid, pid);
    if !background {
        let _ = tcsetpgrp(ctx.stdin_fd, pid);
    }

    let _ = waitpid(pid, None);

    if !background {
        let _ = tcsetpgrp(ctx.stdin_fd, ctx.shell_pgid);
    }
}

fn run_redirect_in(ctx: ShellContext, cmdline: &str, filename: &str, background: bool) {
    let mut parts = cmdline.split_whitespace();
    let Some(cmd) = parts.next() else {
        return;
    };
    let args: Vec<&str> = parts.collect();

    let flags = OFlag::O_RDONLY;

    let pid = match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            child_setup_for_fg();

            let fd = open(filename, flags, Mode::empty()).unwrap();
            dup2(fd, STDIN_FILENO).unwrap();
            close(fd).unwrap();

            exec_command(cmd, &args);

            // filed
            std::process::exit(127);
        }
        Ok(ForkResult::Parent { child }) => child,
        Err(e) => {
            eprintln!("fork failed: {}", e);
            return;
        }
    };

    let _ = setpgid(pid, pid);
    if !background {
        let _ = tcsetpgrp(ctx.stdin_fd, pid);
    }

    let _ = waitpid(pid, None);

    if !background {
        let _ = tcsetpgrp(ctx.stdin_fd, ctx.shell_pgid);
    }
}

fn reap_zombies() {
    loop {
        match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(pid, code)) => {
                eprintln!("[bg done] pid={} exit={}", pid, code);
            }
            Ok(WaitStatus::Signaled(pid, sig, _)) => {
                eprintln!("[bg done] pid={} signal={}", pid, sig);
            }
            Ok(WaitStatus::StillAlive) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

fn child_setup_for_fg() {
    unsafe {
        signal(Signal::SIGINT, SigHandler::SigDfl).unwrap();
    }
}
