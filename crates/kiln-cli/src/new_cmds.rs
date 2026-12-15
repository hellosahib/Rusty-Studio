//! `rusty new [--template compose|views|none] --name <n> [--package <p>] [--min-sdk <n>] <dir>`:
//! a new project from Kiln's embedded templates (`kiln_android::newproject`). Opens no project.

use std::path::PathBuf;
use std::process::ExitCode;

use kiln_android::env;
use kiln_android::newproject::{self, Spec, Template};

use crate::{USAGE, take_opt};

/// Handles `new`; None for every other command.
pub fn dispatch(raw: &[String]) -> Option<ExitCode> {
    if raw.first().map(String::as_str) != Some("new") || raw.iter().any(|a| a == "-h" || a == "--help") {
        return None;
    }
    let spec = match parse(raw[1..].to_vec()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rusty: {e}\n{USAGE}");
            return Some(ExitCode::from(2));
        }
    };
    let made = env::detect(&spec.dir).and_then(|e| newproject::create(&spec, &e.sdk));
    Some(match made {
        Ok(files) => {
            println!("created {} ({}, {} files)", spec.dir.display(), spec.template.title(), files.len());
            println!("AGP {} · Gradle {} · Kotlin {}", newproject::AGP, newproject::GRADLE, newproject::KOTLIN);
            println!("next: rusty --project {} run", spec.dir.display());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("rusty: new: {e:#}");
            ExitCode::FAILURE
        }
    })
}

fn parse(mut a: Vec<String>) -> Result<Spec, String> {
    let template = match take_opt(&mut a, "--template")? {
        None => Template::Compose,
        Some(t) => Template::parse(&t).ok_or(format!("--template is compose, views or none, not `{t}`"))?,
    };
    let name = take_opt(&mut a, "--name")?.ok_or("new needs --name <name>")?;
    let package = take_opt(&mut a, "--package")?.unwrap_or_else(|| newproject::package_from_name(&name));
    let min_sdk = match take_opt(&mut a, "--min-sdk")? {
        None => 24,
        Some(s) => s.parse().map_err(|_| format!("--min-sdk wants an API level, got `{s}`"))?,
    };
    let dir = match a.as_slice() {
        [d] if !d.starts_with('-') => std::path::absolute(PathBuf::from(d)).map_err(|e| e.to_string())?,
        [] => return Err("new needs a directory".into()),
        _ => return Err(format!("unexpected `{}`", a.join(" "))),
    };
    Ok(Spec { template, name, package, min_sdk, dir })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Result<Spec, String> {
        parse(s.split_whitespace().map(String::from).collect())
    }

    #[test]
    fn parses() {
        let s = p("--template views --name Hello --min-sdk 26 /tmp/hello").unwrap();
        assert_eq!((s.template, s.name.as_str(), s.package.as_str(), s.min_sdk), (Template::Views, "Hello", "com.example.hello", 26));
        assert_eq!(s.dir, PathBuf::from("/tmp/hello"));
        assert_eq!(p("--name A --package a.b x").unwrap().template, Template::Compose);
        for bad in ["--name A", "/tmp/x", "--name A --template wear /x", "--name A --min-sdk x /x", "--name A /x /y", "--name A --bogus /x"] {
            assert!(p(bad).is_err(), "{bad}");
        }
    }
}
