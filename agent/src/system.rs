//! The agent's only door to the operating system, so tests can swap it for a recording fake.

use anyhow::{bail, Context, Result};
use std::io::Write;
use std::process::{Command, Stdio};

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

impl System for Real {
    fn check(&mut self, program: &str, args: &[&str]) -> Result<bool> {
        let status = command(program, args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| format!("cannot run {program}"))?;
        Ok(status.success())
    }

    fn run(&mut self, program: &str, args: &[&str], stdin: &str) -> Result<()> {
        let mut child = command(program, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("cannot run {program}"))?;
        // Dropping the handle after writing closes stdin, so programs reading it can finish.
        child.stdin.take().context("no stdin")?.write_all(stdin.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!("{program} {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    fn write(&mut self, path: &str, content: &str) -> Result<()> {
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
