//! Wireless debugging (v2, docs/android-scope.md C4): discover phones advertising
//! `_adb-tls-pairing._tcp` / `_adb-tls-connect._tcp` through adb's own mDNS, pair with the
//! six-digit code, then connect.
//!
//! Unverified: no phone was available, so `adb pair` and `adb connect` were never run against
//! one. The `adb mdns services` line format comes from adb's source (name, type, address,
//! tab-separated); `adb mdns check` was run and works on this Mac.

use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};

use crate::env::Env;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The phone's "Pair device with pairing code" screen is open.
    Pairing,
    /// A paired phone that accepts `adb connect`.
    Connect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    pub name: String,
    pub kind: Kind,
    /// host:port
    pub addr: String,
}

pub fn parse_services(text: &str) -> Vec<Service> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\t').map(str::trim).filter(|s| !s.is_empty());
            let (name, ty, addr) = (f.next()?, f.next()?, f.next()?);
            let kind = match ty.trim_end_matches('.') {
                "_adb-tls-pairing._tcp" => Kind::Pairing,
                "_adb-tls-connect._tcp" => Kind::Connect,
                _ => return None,
            };
            Some(Service {
                name: name.into(),
                kind,
                addr: addr.into(),
            })
        })
        .collect()
}

pub fn services(env: &Env) -> anyhow::Result<Vec<Service>> {
    let out = crate::output_timeout(
        env.command(env.adb()).args(["mdns", "services"]),
        Duration::from_secs(10),
    )?;
    Ok(parse_services(&String::from_utf8_lossy(&out.stdout)))
}

/// `adb pair <addr>`, with the code written to stdin so it never shows in `ps`.
pub fn pair(env: &Env, addr: &str, code: &str) -> anyhow::Result<String> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        bail!("the pairing code is the six digits shown on the phone");
    }
    let mut child = env
        .command(env.adb())
        .args(["pair", addr])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting adb pair")?;
    child
        .stdin
        .take()
        .context("adb stdin")?
        .write_all(format!("{code}\n").as_bytes())?;
    let out = child.wait_with_output()?;
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    match text.lines().find(|l| l.starts_with("Successfully paired")) {
        Some(l) => Ok(l.to_string()),
        None => bail!("adb pair failed: {}", text.trim()),
    }
}

/// `adb connect <addr>` for a `_adb-tls-connect._tcp` service.
pub fn connect(env: &Env, addr: &str) -> anyhow::Result<String> {
    let out = crate::output_timeout(
        env.command(env.adb()).args(["connect", addr]),
        Duration::from_secs(20),
    )?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.starts_with("connected to") || text.starts_with("already connected") {
        Ok(text)
    } else {
        bail!("adb connect failed: {text}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mdns_services() {
        let text = "List of discovered mdns services\n\
            adb-1A2B3C-xYz\t_adb-tls-pairing._tcp.\t192.168.1.5:37011\n\
            adb-1A2B3C-xYz\t_adb-tls-connect._tcp\t192.168.1.5:41923\n\
            other\t_http._tcp\t192.168.1.9:80\n";
        let s = parse_services(text);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].kind, Kind::Pairing);
        assert_eq!(
            s[1],
            Service {
                name: "adb-1A2B3C-xYz".into(),
                kind: Kind::Connect,
                addr: "192.168.1.5:41923".into()
            }
        );
    }
}
