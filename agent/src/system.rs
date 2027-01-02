//! The agent's only door to the operating system, so tests can swap it for a recording fake.

use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub trait System {
    /// Runs a program. Ok(false) means it ran and exited non-zero.
    fn check(&mut self, program: &str, args: &[&str]) -> Result<bool>;
    /// Runs a program that must succeed; `stdin` is written to it. Errors carry its stderr.
    fn run(&mut self, program: &str, args: &[&str], stdin: &str) -> Result<()>;
    fn write(&mut self, path: &str, content: &str) -> Result<()>;
    /// Removes a file; a missing file is fine.
    fn remove(&mut self, path: &str) -> Result<()>;
    fn read(&mut self, path: &str) -> Option<String>;
    /// File names in a directory; empty if it doesn't exist.
    fn list(&mut self, dir: &str) -> Vec<String>;
}

pub struct Real;

/// Kept from every program the agent starts: many run as an account's user, who can read the
/// environment of their own processes and could then sign requests for every account.
const SECRET: &str = "AGENT_SECRET";

/// A program as the agent starts it. What runs as a hosting account (`runuser`) may end up
/// running the client's own code (a restored backup's SQL file can make the database client
/// start a program). So it gets an empty environment instead of root's, and its own session:
/// without the agent's terminal, if the agent was started from one.
fn command(program: &str, args: &[&str]) -> Command {
    if program != "runuser" {
        let mut command = Command::new(program);
        command.args(args).env_remove(SECRET);
        return command;
    }
    let mut command = Command::new("setsid");
    command.arg("--wait").arg(program).args(args).env_clear().env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    command
}

/// How long one program may run (`AGENT_STEP_SECONDS`, 15 minutes unless set). The agent does one
/// thing at a time, and much of it touches what an account controls: a named pipe where a file
/// is expected, a locked table, or a process that stops the helper running as the account would
/// otherwise hold up every account's actions until someone restarts the agent.
fn limit() -> Duration {
    Duration::from_secs(std::env::var("AGENT_STEP_SECONDS").ok().and_then(|secs| secs.parse().ok()).unwrap_or(900))
}

/// Starts a program so that all of it can be ended through its process group: as the leader of
/// a new one, or, for what `command` starts with `setsid`, as the leader of its new session
/// (`setsid` only stays the same process when it is not a group leader already).
fn start(command: &mut Command, program: &str) -> std::io::Result<Child> {
    #[cfg(unix)]
    if program != "runuser" {
        std::os::unix::process::CommandExt::process_group(command, 0);
    }
    let _ = program;
    command.spawn()
}

/// Waits for a program, but no longer than `limit()`: then it and what it started are killed
/// (which also ends a stopped process). Returns its exit status and what it wrote to stderr.
fn finish(mut child: Child, what: &str, errors: Option<Errors>) -> Result<(ExitStatus, String)> {
    // Read on the side: a process the program left behind may keep its end open for good.
    let (tx, rx) = std::sync::mpsc::channel();
    let pipe = errors.as_ref().and_then(|errors| errors.try_clone().ok());
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            // The first 16 KiB are kept for the message; the rest is read and dropped, so a
            // program that complains without end neither fills the memory nor blocks on the pipe.
            let _ = Read::by_ref(&mut pipe).take(16 * 1024).read_to_end(&mut bytes);
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
        }
        let _ = tx.send(String::from_utf8_lossy(&bytes).trim().to_owned());
    });
    let deadline = Instant::now() + limit();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            // What the program left running in its group ends with it: an account's restore or
            // cron line could otherwise leave a process that holds our pipe (and the thread
            // reading it) for as long as it likes. Daemons start their own session and stay.
            let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]).stderr(Stdio::null()).status();
            break status;
        }
        if Instant::now() >= deadline {
            let _ = Command::new("kill").args(["-KILL", "--", &format!("-{}", child.id())]).status();
            let _ = child.kill();
            let _ = child.wait();
            // As below: a program that left the group still holds the other end.
            if let Some(errors) = &errors {
                let _ = errors.shutdown(std::net::Shutdown::Both);
            }
            bail!("{what} took longer than {} seconds and was stopped", limit().as_secs());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let said = rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    // Our end is closed for reading now, which ends the thread above whoever still holds the
    // other end: a program that left the group (setsid) would else cost one thread and one open
    // file per call, until the agent has none left for anybody.
    if let Some(errors) = errors {
        let _ = errors.shutdown(std::net::Shutdown::Both);
    }
    Ok((status, said))
}

/// Where a program's complaints arrive: a socket and not a pipe, because only a socket's reader
/// can be told to stop while somebody still holds the writing end.
#[cfg(unix)]
type Errors = std::os::unix::net::UnixStream;
#[cfg(unix)]
fn errors() -> Result<(Stdio, Option<Errors>)> {
    let (ours, theirs) = Errors::pair()?;
    Ok((Stdio::from(std::os::fd::OwnedFd::from(theirs)), Some(ours)))
}
// The agent runs on Linux; elsewhere (tests on a developer's machine) nothing is read.
#[cfg(not(unix))]
type Errors = std::net::TcpStream;
#[cfg(not(unix))]
fn errors() -> Result<(Stdio, Option<Errors>)> {
    Ok((Stdio::null(), None))
}

impl System for Real {
    fn check(&mut self, program: &str, args: &[&str]) -> Result<bool> {
        let child = start(command(program, args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()), program)
            .with_context(|| format!("cannot run {program}"))?;
        Ok(finish(child, program, None)?.0.success())
    }

    fn run(&mut self, program: &str, args: &[&str], stdin: &str) -> Result<()> {
        let (theirs, ours) = errors()?;
        let mut child = start(command(program, args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(theirs), program)
            .with_context(|| format!("cannot run {program}"))?;
        // Dropping the handle after writing closes stdin, so programs reading it can finish.
        child.stdin.take().context("no stdin")?.write_all(stdin.as_bytes())?;
        let (status, stderr) = finish(child, program, ours)?;
        if !status.success() {
            bail!("{program} {}: {stderr}", args.join(" "));
        }
        Ok(())
    }

    fn write(&mut self, path: &str, content: &str) -> Result<()> {
        // A file that is there is replaced in one step, with its rights and owner: written in
        // place it is empty first, and stays so when the disk is full; that would be the end of
        // an account's mailboxes, or of the mail tables for everybody.
        #[cfg(unix)]
        if let (Ok(old), Some((dir, name))) = (std::fs::metadata(path), path.rsplit_once('/')) {
            use std::io::Write;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            // Hidden: nginx and cron read every other file of their folders.
            let new = format!("{dir}/.{name}.new");
            let written = (|| -> std::io::Result<()> {
                let _ = std::fs::remove_file(&new);
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
                file.write_all(content.as_bytes())?;
                file.sync_all()?;
                std::os::unix::fs::chown(&new, Some(old.uid()), Some(old.gid()))?;
                std::fs::set_permissions(&new, old.permissions())?;
                std::fs::rename(&new, path)
            })();
            if written.is_err() {
                let _ = std::fs::remove_file(&new);
            }
            return written.with_context(|| format!("cannot write {path}"));
        }
        std::fs::write(path, content).with_context(|| format!("cannot write {path}"))
    }

    fn remove(&mut self, path: &str) -> Result<()> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("cannot remove {path}")),
            _ => Ok(()),
        }
    }

    fn read(&mut self, path: &str) -> Option<String> {
        // Not only UTF-8: an operator's nginx file with a Latin-1 comment must still be read.
        std::fs::read(path).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    fn list(&mut self, dir: &str) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
            .unwrap_or_default()
    }
}

/// Records what would have been done. Knows just enough to answer `id -u` and `nginx -t`.
#[cfg(test)]
#[derive(Default)]
pub struct Fake {
    pub log: Vec<String>,
    pub files: std::collections::BTreeMap<String, String>,
    pub users: std::collections::BTreeSet<String>,
    /// Makes `nginx -t` fail, as it would on a broken config.
    pub nginx_broken: bool,
    /// Whether certbot gets its certificate (it doesn't while a domain points elsewhere).
    pub certbot_ok: bool,
    /// Every SQL statement sent to the database.
    pub sql: String,
    /// No domain has the TXT record that proves whose it is.
    pub unproven: bool,
}

#[cfg(test)]
impl System for Fake {
    fn check(&mut self, program: &str, args: &[&str]) -> Result<bool> {
        Ok(match program {
            "id" => self.users.contains(args[1]),
            "sh" if args.get(2) == Some(&"txt") => !self.unproven,
            "certbot" => {
                self.log.push(format!("certbot {}", args.join(" ")));
                let name = args[args.iter().position(|a| *a == "--cert-name").unwrap() + 1];
                let cert = format!("/etc/letsencrypt/live/{name}/fullchain.pem");
                match args[0] {
                    "delete" => self.files.remove(&cert).is_some(),
                    _ if self.certbot_ok => {
                        self.files.insert(cert, "PEM".into());
                        true
                    }
                    _ => false,
                }
            }
            _ => true,
        })
    }

    fn run(&mut self, program: &str, args: &[&str], stdin: &str) -> Result<()> {
        // Passwords arrive on stdin; keep them out of the log like a real process list would.
        if args == ["-c", "mysql"] {
            self.sql += stdin;
            return Ok(());
        }
        // openssl writes the hash of the password on stdin to the file named last.
        if args.get(1).is_some_and(|script| script.contains("openssl passwd")) {
            self.files.insert(args[3].into(), format!("$6$salt${}\n", stdin.trim()));
            return Ok(());
        }
        self.log.push(format!("{program} {}", args.join(" ")));
        match program {
            "useradd" => {
                self.users.insert(args.last().unwrap().to_string());
            }
            "userdel" => {
                self.users.remove(*args.last().unwrap());
            }
            "nginx" if self.nginx_broken => bail!("nginx -t: config test failed"),
            _ => {}
        }
        Ok(())
    }

    fn write(&mut self, path: &str, content: &str) -> Result<()> {
        self.files.insert(path.into(), content.into());
        Ok(())
    }

    fn remove(&mut self, path: &str) -> Result<()> {
        self.files.remove(path);
        Ok(())
    }

    fn read(&mut self, path: &str) -> Option<String> {
        self.files.get(path).cloned()
    }

    fn list(&mut self, dir: &str) -> Vec<String> {
        let prefix = format!("{dir}/");
        self.files.keys().filter_map(|p| p.strip_prefix(&prefix)).filter(|n| !n.contains('/')).map(str::to_owned).collect()
    }
}
