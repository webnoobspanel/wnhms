//! Mailboxes of hosting accounts, for Postfix (takes mail in) and Dovecot (stores it, serves IMAP,
//! checks passwords).
//!
//! The agent keeps one file per account, `<mail_dir>/private/wn<id>`, with a line
//! `address:{SHA512-CRYPT}hash` per mailbox and `address:>target` per forwarding address
//! (`*@domain` for all of a domain's addresses that do not exist), and
//! derives from all of them the five files the mail servers read (README: "Mailboxes"). `private/` is for root and Dovecot alone: the hashes stay
//! out of reach of the accounts' own scripts. Mail lies in the account's home, `mail/<domain>/<local part>/`, and
//! belongs to the account's user: it counts towards the disk quota and goes when the account goes.

use crate::hosting::{say, Config};
use crate::system::System;
use anyhow::{bail, Context, Result};

/// First line of the file of an account whose mailboxes take mail but let nobody log in.
const SUSPENDED: &str = "# suspended";

const MOST: usize = 200;

/// How many addresses the plan allows: `{"mail_addresses": 5}` in the product's module
/// configuration, else 200.
pub fn most(config: &serde_json::Value) -> usize {
    config["mail_addresses"].as_u64().map_or(MOST, |n| n as usize)
}

fn full(boxes: &[(String, String)], most: usize) -> Result<()> {
    if boxes.len() >= most {
        return Err(say("An account holds at most {} addresses", &[&most.to_string()]));
    }
    Ok(())
}

fn file(cfg: &Config, user: &str) -> String {
    format!("{}/private/{user}", cfg.mail_dir)
}

/// The account's addresses as (address, password hash or ">target"), and whether the account is suspended.
fn load(sys: &mut impl System, cfg: &Config, user: &str) -> (Vec<(String, String)>, bool) {
    let content = sys.read(&file(cfg, user)).unwrap_or_default();
    let boxes = content.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(':')).map(|(a, h)| (a.to_owned(), h.to_owned())).collect();
    (boxes, content.starts_with(SUSPENDED))
}

fn store(sys: &mut impl System, cfg: &Config, user: &str, boxes: &[(String, String)], suspended: bool) -> Result<()> {
    if boxes.is_empty() {
        sys.remove(&file(cfg, user))?;
    } else {
        sys.run("mkdir", &["-p", "-m", "700", &format!("{}/private", cfg.mail_dir)], "")?;
        let lines: String = boxes.iter().map(|(address, hash)| format!("{address}:{hash}\n")).collect();
        sys.write(&file(cfg, user), &format!("{}{lines}", if suspended { format!("{SUSPENDED}\n") } else { String::new() }))?;
    }
    publish(sys, cfg)
}

/// Writes what the mail servers read, from the files of all accounts, and tells them.
fn publish(sys: &mut impl System, cfg: &Config) -> Result<()> {
    let (mut passwd, mut users, mut mailboxes, mut forwards) = (String::new(), String::new(), String::new(), String::new());
    let mut domains = std::collections::BTreeSet::new();
    let mut accounts: Vec<String> = sys.list(&format!("{}/private", cfg.mail_dir)).into_iter().filter(|n| n.strip_prefix("wn").is_some_and(|id| id.parse::<i64>().is_ok())).collect();
    accounts.sort();
    for user in accounts {
        let (boxes, suspended) = load(sys, cfg, &user);
        for (address, hash) in boxes {
            let Some((local, domain)) = address.split_once('@') else { continue };
            domains.insert(domain.to_owned());
            if let Some(target) = hash.strip_prefix('>') {
                // "*@example.org" is the domain's catch-all, which Postfix writes "@example.org".
                forwards += &format!("{} {target}\n", address.strip_prefix('*').unwrap_or(&address));
                continue;
            }
            // Keeps a mailbox's mail out of its domain's catch-all.
            forwards += &format!("{address} {address}\n");
            if !suspended {
                passwd += &format!("{address}:{hash}\n");
            }
            // Dovecot's passwd-file layout: name, password, uid, gid, gecos, home.
            users += &format!("{address}::{user}:{user}::{}/{user}/mail/{domain}/{local}\n", cfg.web_root);
            // Read by Postfix twice: the address exists, and its owner is who logs in under it.
            mailboxes += &format!("{address} {address}\n");
        }
    }
    // Dovecot notices a changed file by its size and its modification time in whole seconds. A new
    // password changes neither unless a second has passed since the last change, and the old
    // password would stay valid: so no two changes within one second.
    sys.run("sleep", &["1"], "")?;
    sys.write(&format!("{}/private/passwd", cfg.mail_dir), &passwd)?;
    sys.write(&format!("{}/users", cfg.mail_dir), &users)?;
    sys.write(&format!("{}/mailboxes", cfg.mail_dir), &mailboxes)?;
    sys.write(&format!("{}/forwards", cfg.mail_dir), &forwards)?;
    sys.write(&format!("{}/domains", cfg.mail_dir), &domains.iter().map(|d| format!("{d} OK\n")).collect::<String>())?;
    if !cfg.mail_update.is_empty() {
        sys.run("sh", &["-c", &cfg.mail_update], "").context("telling the mail server")?;
    }
    Ok(())
}

/// A slow, salted hash of the password, made by openssl; the password travels on stdin and the
/// result through a file under /run, where only root writes.
fn hash(sys: &mut impl System, user: &str, password: &str) -> Result<String> {
    let out = format!("/run/webnoobs-hash-{user}");
    sys.run("sh", &["-c", "umask 077; openssl passwd -6 -stdin > \"$1\"", "sh", &out], &format!("{password}\n")).context("hashing the password")?;
    let hash = sys.read(&out).unwrap_or_default().trim().to_owned();
    sys.remove(&out)?;
    if !hash.starts_with("$6$") {
        bail!("openssl returned no password hash");
    }
    Ok(format!("{{SHA512-CRYPT}}{hash}"))
}

/// The address in lower case, if it is one this account may have: a plain local part at one of
/// its domains. It ends up in file names and in the mail servers' tables, hence the short alphabet.
pub fn valid_address(input: &str, domains: &[String]) -> Result<String> {
    let address = input.trim().to_ascii_lowercase();
    let valid = address.split_once('@').is_some_and(|(local, domain)| {
        (1..=64).contains(&local.len())
            && local.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            && local.as_bytes()[0].is_ascii_alphanumeric()
            && !local.ends_with('.')
            && !local.contains("..")
            && domains.iter().any(|d| d == domain)
    });
    if !valid {
        return Err(say("\"{}\" is not a mailbox address of this account (expected e.g. info@{})", &[input.trim(), domains.first().map_or("", |d| d.as_str())]));
    }
    Ok(address)
}

/// The account's mailbox addresses.
pub fn addresses(sys: &mut impl System, cfg: &Config, user: &str) -> Vec<String> {
    load(sys, cfg, user).0.into_iter().map(|(address, _)| address).collect()
}

/// Creates the mailbox, or with `new` false gives an existing one this password.
pub fn set(sys: &mut impl System, cfg: &Config, user: &str, address: &str, password: &str, new: bool, most: usize) -> Result<()> {
    let (mut boxes, suspended) = load(sys, cfg, user);
    let at = boxes.iter().position(|(a, _)| a == address);
    let forwarding = at.is_some_and(|at| boxes[at].1.starts_with('>'));
    let hash = match (at, new) {
        (Some(_), true) => return Err(say("The address {} already exists", &[address])),
        (None, false) => return Err(say("There is no mailbox {}", &[address])),
        (Some(_), false) if forwarding => return Err(say("There is no mailbox {}", &[address])),
        _ => hash(sys, user, password)?,
    };
    match at {
        Some(at) => boxes[at].1 = hash,
        None => {
            full(&boxes, most)?;
            boxes.push((address.to_owned(), hash))
        }
    }
    store(sys, cfg, user, &boxes, suspended)?;
    // A new password is often set because somebody else knows the old one: their session goes.
    if !new {
        end_sending_once(sys, user);
        end_reading(sys, address);
    }
    Ok(())
}

/// Makes `address` a forwarding address: its mail goes on to `target`, anywhere, and is not kept.
pub fn forward(sys: &mut impl System, cfg: &Config, user: &str, address: &str, target: &str, most: usize) -> Result<()> {
    let (mut boxes, suspended) = load(sys, cfg, user);
    if boxes.iter().any(|(a, _)| a == address) {
        return Err(say("The address {} already exists", &[address]));
    }
    full(&boxes, most)?;
    boxes.push((address.to_owned(), format!(">{target}")));
    store(sys, cfg, user, &boxes, suspended)
}

/// Where mail may be forwarded to: any plain address, in lower case. It goes into Postfix's table.
pub fn valid_target(input: &str) -> Option<String> {
    let target = input.trim().to_ascii_lowercase();
    let (local, domain) = target.split_once('@')?;
    let plain = (1..=64).contains(&local.len()) && local.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._+-".contains(&b));
    (plain && crate::hosting::valid_domain(domain).is_ok_and(|valid| valid == domain)).then_some(target)
}

/// Removes the mailbox and the mail in it, or the forwarding address. `listed`: billing still
/// shows the address. Then one that is gone from the account's file is a removal that failed
/// half-way (the tables not written, the mail not deleted), and this finishes it.
pub fn remove(sys: &mut impl System, cfg: &Config, user: &str, address: &str, listed: bool) -> Result<()> {
    let (mut boxes, suspended) = load(sys, cfg, user);
    let at = boxes.iter().position(|(a, _)| a == address);
    let (true, Some((local, domain))) = (at.is_some() || listed, address.split_once('@')) else {
        return Err(say("There is no address {}", &[address]));
    };
    // A forwarding address has no login, so no session to end.
    let mailbox = at.is_none_or(|at| !boxes.remove(at).1.starts_with('>'));
    store(sys, cfg, user, &boxes, suspended)?;
    if mailbox {
        end_sending_once(sys, user);
        end_reading(sys, address);
    }
    // Deleted by the account's own user: whatever the client has put at that path, only their
    // own rights apply.
    let dir = format!("{}/{user}/mail/{domain}/{local}", cfg.web_root);
    sys.run("runuser", &["-u", user, "--", "rm", "-rf", "--", &dir], "").context("deleting the mail")
}

/// A suspended account's mailboxes still take mail, but nobody can log in to read or send.
pub fn suspend(sys: &mut impl System, cfg: &Config, user: &str, suspended: bool) -> Result<()> {
    let (boxes, _) = load(sys, cfg, user);
    // Also when the account's file says so already: a first try may have written it and then
    // failed to tell the mail servers, and they would go on with the old tables.
    if cfg.mail_dir.is_empty() {
        return Ok(());
    }
    if !boxes.is_empty() {
        store(sys, cfg, user, &boxes, suspended)?;
    }
    // Also without a mailbox left: one removed a minute ago may still have its session open.
    if suspended {
        end_sending(sys);
    }
    Ok(())
}

/// A login on port 587 lasts as long as its connection, and that runs as Postfix, not as the
/// account: the account's end does not reach it. So the open connections of that port end here;
/// mail programs of other accounts connect again. None open is fine.
/// For what a client does themselves (a new password, a removed address): at most once in ten
/// minutes per account. The connections of every account end with it, and a client repeating
/// the action in a loop would keep everybody's mail program from sending.
/// shortcut: a second change within the ten minutes leaves an open port 587 session alone;
/// end single sessions once Postfix can be asked for one login's connections.
fn end_sending_once(sys: &mut impl System, user: &str) {
    static LAST: std::sync::Mutex<Vec<(String, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    last.retain(|(_, at)| at.elapsed().as_secs() < 600);
    if !last.iter().any(|(who, _)| who == user) {
        last.push((user.to_owned(), std::time::Instant::now()));
        end_sending(sys);
    }
}

fn end_sending(sys: &mut impl System) {
    let _ = sys.check("pkill", &["-f", "^smtpd -n submission"]);
}

/// Dovecot asks for the password at login only: an open IMAP session of that mailbox would go on
/// reading new mail with the old one. No session open is fine.
fn end_reading(sys: &mut impl System, address: &str) {
    let _ = sys.check("doveadm", &["kick", address]);
}

/// Forgets all mailboxes of an account that is being terminated; the mail goes with its home.
pub fn forget(sys: &mut impl System, cfg: &Config, user: &str) -> Result<()> {
    // Also when the account's file is gone already: a first try may have removed it and then
    // failed to tell the mail servers, which would go on with its addresses.
    if cfg.mail_dir.is_empty() {
        return Ok(());
    }
    store(sys, cfg, user, &[], false)?;
    // After the tables, so that a mail program connecting again at once finds the login gone.
    end_sending(sys);
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_account_has_room_for_a_limited_number_of_addresses() {
        let boxes = vec![(String::new(), String::new()); super::MOST];
        let plan = |config| super::most(&config);
        assert!(super::full(&boxes[1..], plan(serde_json::json!({}))).is_ok() && super::full(&boxes, plan(serde_json::json!({}))).is_err());
        // A plan with its own number; a number that is none leaves the usual limit.
        assert!(super::full(&boxes[..4], plan(serde_json::json!({ "mail_addresses": 5 }))).is_ok());
        assert!(super::full(&boxes[..5], plan(serde_json::json!({ "mail_addresses": 5 }))).is_err());
        assert!(super::full(&boxes[..1], plan(serde_json::json!({ "mail_addresses": 0 }))).is_err());
        assert_eq!(plan(serde_json::json!({ "mail_addresses": "many" })), super::MOST);
    }
}
