//! `rusty git …`: status, gutter hunks, stage, unstage, commit, branches and switch through the
//! git CLI (kiln-git). No fetch, pull or push.

use std::path::PathBuf;
use std::process::ExitCode;

use kiln_git::{Change, Repo};

use crate::{USAGE, take_opt};

#[derive(Debug, PartialEq)]
enum Cmd {
    Status,
    Diff(PathBuf),
    Stage(Vec<PathBuf>),
    Unstage(Vec<PathBuf>),
    Commit(String),
    Branches,
    Switch(String),
}

/// Handles `git …`; None for every other command.
pub fn dispatch(raw: &[String]) -> Option<ExitCode> {
    let first = raw.iter().enumerate().find(|(i, a)| !a.starts_with('-') && (*i == 0 || raw[i - 1] != "--project"))?.1;
    if first != "git" || raw.iter().any(|a| a == "-h" || a == "--help") {
        return None;
    }
    let mut a = raw.to_vec();
    let (project, cmd) = match take_opt(&mut a, "--project").and_then(|p| Ok((p, parse(a)?))) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("rusty: {e}\n{USAGE}");
            return Some(ExitCode::from(2));
        }
    };
    Some(match run(cmd, project.map(PathBuf::from)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rusty: {e}");
            ExitCode::FAILURE
        }
    })
}

fn parse(mut a: Vec<String>) -> Result<Cmd, String> {
    let at = a.iter().position(|x| x == "git").expect("dispatch saw it");
    a.remove(at);
    let message = take_opt(&mut a, "-m")?;
    let paths = |rest: &[String]| -> Result<Vec<PathBuf>, String> {
        if rest.is_empty() {
            return Err("give one or more paths".into());
        }
        Ok(rest.iter().map(PathBuf::from).collect())
    };
    let cmd = match (a.first().map(String::as_str), &a[1.min(a.len())..]) {
        (Some("status"), []) => Cmd::Status,
        (Some("diff"), [p]) => Cmd::Diff(p.into()),
        (Some("stage"), rest) => Cmd::Stage(paths(rest)?),
        (Some("unstage"), rest) => Cmd::Unstage(paths(rest)?),
        (Some("commit"), []) => Cmd::Commit(message.clone().ok_or("commit needs -m <message>")?),
        (Some("branches"), []) => Cmd::Branches,
        (Some("switch"), [b]) => Cmd::Switch(b.clone()),
        _ => return Err(format!("unknown command `git {}`", a.join(" "))),
    };
    if message.is_some() && !matches!(cmd, Cmd::Commit(_)) {
        return Err("-m applies only to `git commit`".into());
    }
    Ok(cmd)
}

fn run(cmd: Cmd, project: Option<PathBuf>) -> std::io::Result<()> {
    // Paths on the command line are relative to --project when given, else to the current
    // directory, as in git.
    let base = std::env::current_dir()?.join(project.unwrap_or_default());
    let repo = Repo::open(&base)?;
    let abs = |ps: Vec<PathBuf>| ps.into_iter().map(|p| base.join(p)).collect::<Vec<_>>();
    match cmd {
        Cmd::Status => {
            let s = repo.status()?;
            let mut head = format!("## {}", s.branch.as_deref().unwrap_or("HEAD (detached)"));
            if let Some(u) = &s.upstream {
                head += &format!("...{u} [ahead {}, behind {}]", s.ahead, s.behind);
            }
            println!("{head}");
            for f in &s.files {
                let flag = if f.conflict { " (conflict)" } else { "" };
                match &f.orig {
                    Some(o) => println!("{}{} {} -> {}{flag}", f.x, f.y, o.display(), f.path.display()),
                    None => println!("{}{} {}{flag}", f.x, f.y, f.path.display()),
                }
            }
        }
        Cmd::Diff(p) => {
            // 1-based line ranges, as the editor's gutter shows them.
            for h in repo.diff_hunks(&base.join(p))? {
                match h.change {
                    Change::Deleted => println!("deleted {} line(s) above line {}", h.len, h.start + 1),
                    c => println!("{} {}-{}", if c == Change::Added { "added" } else { "modified" }, h.start + 1, h.start + h.len),
                }
            }
        }
        Cmd::Stage(ps) => print_out(repo.stage(&abs(ps))?),
        Cmd::Unstage(ps) => print_out(repo.unstage(&abs(ps))?),
        Cmd::Commit(m) => println!("{}", repo.commit(&m)?),
        Cmd::Branches => {
            for b in repo.branches()? {
                println!("{} {}", if b.current { '*' } else { ' ' }, b.name);
            }
        }
        Cmd::Switch(b) => print_out(repo.switch(&b)?),
    }
    Ok(())
}

fn print_out(s: String) {
    if !s.is_empty() {
        println!("{s}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Cmd, String> {
        parse(a.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn parses() {
        assert_eq!(p(&["git", "status"]), Ok(Cmd::Status));
        assert_eq!(p(&["git", "commit", "-m", "fix: x"]), Ok(Cmd::Commit("fix: x".into())));
        assert_eq!(p(&["git", "stage", "a.kt", "b b.kt"]), Ok(Cmd::Stage(vec!["a.kt".into(), "b b.kt".into()])));
        assert_eq!(p(&["git", "switch", "dev"]), Ok(Cmd::Switch("dev".into())));
        assert!(p(&["git", "commit"]).is_err());
        assert!(p(&["git", "stage"]).is_err());
        assert!(p(&["git", "push"]).is_err());
        assert!(p(&["git", "status", "-m", "x"]).is_err());
    }
}
