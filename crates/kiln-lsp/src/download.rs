//! Fetch, verify and unpack a language server or JDK into the servers cache.
//!
//! Nothing here runs without `confirmed`: the caller must have the user's yes for this exact
//! artifact. HTTPS only (redirects too) via /usr/bin/curl, SHA-256 via /usr/bin/shasum,
//! unpacking via /usr/bin/tar (bsdtar: tar.gz and zip; it refuses `..` and absolute member
//! paths), then one rename into place so a half-unpacked server is never seen as installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail, ensure};

/// A pinned download. `url` and `sha256` are copied from the vendor's own pages; an artifact
/// with either missing refuses to install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub name: &'static str,
    pub version: &'static str,
    pub url: &'static str,
    /// Lowercase hex, as the vendor publishes it.
    pub sha256: &'static str,
    /// Where the checksum was read, for the record.
    pub sha256_source: &'static str,
    pub size: Option<u64>,
}

impl Artifact {
    /// `<name>-<version>`, the directory it unpacks into.
    pub fn dir_name(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }

    fn pinned(&self) -> anyhow::Result<()> {
        ensure!(self.url.starts_with("https://"), "{}: no pinned HTTPS URL; refusing", self.dir_name());
        ensure!(
            self.sha256.len() == 64 && self.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
            "{}: no pinned SHA-256; refusing",
            self.dir_name()
        );
        Ok(())
    }
}

/// Download `a` into `<dir>/<name>-<version>/` and return that path. Refuses unless
/// `confirmed`; returns the existing path if it is already installed.
pub fn install(a: &Artifact, dir: &Path, confirmed: bool) -> anyhow::Result<PathBuf> {
    ensure!(confirmed, "{}: download not confirmed by the user", a.dir_name());
    a.pinned()?;
    let dest = dir.join(a.dir_name());
    if dest.exists() {
        return Ok(dest);
    }
    fs::create_dir_all(dir)?;
    let part = dir.join(format!(".{}.download-{}", a.dir_name(), std::process::id()));
    let file_name = a.url.rsplit('/').next().unwrap_or("archive");
    let archive = part.join(file_name);
    fs::create_dir_all(&part)?;
    let r = (|| {
        let status = Command::new("/usr/bin/curl")
            .args(["-fL", "--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"])
            .args(["--connect-timeout", "30", "--retry", "2", "-o"])
            .arg(&archive)
            .arg(a.url)
            .status()
            .context("running /usr/bin/curl")?;
        ensure!(status.success(), "{}: curl failed ({status})", a.url);
        verify_and_extract(&archive, a.sha256, &dest)
    })();
    let _ = fs::remove_dir_all(&part);
    r.map(|_| dest)
}

/// SHA-256 of `path`, lowercase hex.
pub fn sha256(path: &Path) -> anyhow::Result<String> {
    let out = Command::new("/usr/bin/shasum").args(["-a", "256", "-b"]).arg(path).output()?;
    ensure!(out.status.success(), "shasum {}: {}", path.display(), String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.split_whitespace().next().unwrap_or("").to_ascii_lowercase())
}

/// Check `archive` against `expected`, unpack it beside `dest`, then rename into `dest`.
/// On a mismatch nothing is unpacked.
pub fn verify_and_extract(archive: &Path, expected: &str, dest: &Path) -> anyhow::Result<()> {
    let got = sha256(archive)?;
    if !got.eq_ignore_ascii_case(expected.trim()) {
        bail!("{}: SHA-256 mismatch: expected {expected}, got {got}", archive.display());
    }
    if dest.exists() {
        bail!("{} already exists", dest.display());
    }
    let parent = dest.parent().context("destination has no parent")?;
    let name = dest.file_name().context("destination has no name")?.to_string_lossy();
    let tmp = parent.join(format!(".{name}.unpack-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let r = (|| {
        let out = Command::new("/usr/bin/tar").arg("-xf").arg(archive).arg("-C").arg(&tmp).output()?;
        ensure!(out.status.success(), "tar: {}", String::from_utf8_lossy(&out.stderr).trim());
        fs::rename(&tmp, dest).with_context(|| format!("moving into {}", dest.display()))
    })();
    if r.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kiln-lsp-dl-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// A local tar.gz holding `pkg/bin/run`.
    fn archive(dir: &Path) -> PathBuf {
        let src = dir.join("src");
        fs::create_dir_all(src.join("pkg/bin")).unwrap();
        fs::write(src.join("pkg/bin/run"), "#!/bin/sh\n").unwrap();
        let a = dir.join("pkg.tar.gz");
        let ok = Command::new("/usr/bin/tar").arg("-czf").arg(&a).arg("-C").arg(&src).arg("pkg").status().unwrap();
        assert!(ok.success());
        a
    }

    #[test]
    fn known_digest() {
        let d = scratch("digest");
        fs::write(d.join("f"), "hello\n").unwrap();
        assert_eq!(sha256(&d.join("f")).unwrap(), "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn verifies_then_extracts() {
        let d = scratch("ok");
        let a = archive(&d);
        let sum = sha256(&a).unwrap();
        let dest = d.join("servers/pkg-1.0");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        verify_and_extract(&a, &sum.to_uppercase(), &dest).unwrap();
        assert!(dest.join("pkg/bin/run").is_file());
        let left: Vec<_> = fs::read_dir(dest.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["pkg-1.0"], "no temp dir left behind");
        assert!(verify_and_extract(&a, &sum, &dest).is_err(), "never overwrites");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn extracts_zip() {
        let d = scratch("zip");
        archive(&d);
        let z = d.join("pkg.sit"); // JetBrains' macOS archives are zips named .sit
        let ok = Command::new("/usr/bin/tar").args(["--format", "zip", "-cf"]).arg(&z).arg("-C").arg(d.join("src")).arg("pkg").status().unwrap();
        assert!(ok.success());
        let dest = d.join("pkg-zip");
        verify_and_extract(&z, &sha256(&z).unwrap(), &dest).unwrap();
        assert!(dest.join("pkg/bin/run").is_file());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn mismatch_extracts_nothing() {
        let d = scratch("bad");
        let a = archive(&d);
        let dest = d.join("servers/pkg-1.0");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let e = verify_and_extract(&a, &"0".repeat(64), &dest).unwrap_err();
        assert!(e.to_string().contains("mismatch"), "{e}");
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn install_fails_closed() {
        let d = scratch("closed");
        let a = Artifact { name: "x", version: "1", url: "https://example.invalid/x.tar.gz", sha256: "", sha256_source: "", size: None };
        let e = install(&a, &d, true).unwrap_err().to_string();
        assert!(e.contains("no pinned SHA-256"), "{e}");
        let a = Artifact { sha256: "0000000000000000000000000000000000000000000000000000000000000000", ..a };
        assert!(install(&a, &d, false).unwrap_err().to_string().contains("not confirmed"));
        let a = Artifact { url: "http://example.invalid/x", ..a };
        assert!(install(&a, &d, true).unwrap_err().to_string().contains("HTTPS"));
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0, "nothing fetched");
        let _ = fs::remove_dir_all(&d);
    }
}
