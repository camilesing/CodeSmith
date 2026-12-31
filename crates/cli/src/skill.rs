//! `codesmith skill link|unlink` — bring another agent's skills into
//! CodeSmith's skills directory with symlinks. The linking itself lives in
//! `codesmith_agent_runtime::skills::link`; this module is the argument
//! surface, the source resolution, and the report.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use codesmith_agent_runtime::skills::link::{
    LinkAction, LinkPlan, PlannedLink, UnlinkOutcome, git_checkout_root, unlink,
};
use codesmith_agent_runtime::utils::display_path;

use crate::config::Config;

#[derive(Debug, Clone, Args)]
pub(crate) struct SkillArgs {
    #[command(subcommand)]
    pub(crate) command: SkillCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum SkillCommand {
    /// Symlink skills from another agent's directory (or any directory) into
    /// CodeSmith's skills directory, one link per skill
    Link {
        /// `codex` (~/.codex/skills), `claude` (~/.claude/skills), or a directory path
        #[arg(value_name = "SOURCE", required = true)]
        sources: Vec<String>,
        /// Print what would be linked without creating anything
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Remove skill symlinks; a real skill directory is never removed
    Unlink {
        /// Link names, as `skill link` reports them
        #[arg(value_name = "NAME", required = true)]
        names: Vec<String>,
        /// Print what would be removed without removing anything
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

pub(crate) fn run_skill_command(config: &Config, command: SkillCommand) -> Result<()> {
    let dest = config.skills_dir();
    match command {
        SkillCommand::Link { sources, dry_run } => run_link(&dest, &sources, dry_run),
        SkillCommand::Unlink { names, dry_run } => run_unlink(&dest, &names, dry_run),
    }
}

/// One `link` source: a named agent's global skills directory, or a path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    Agent { name: String, dir: PathBuf },
    Dir(PathBuf),
}

/// `codex` and `claude` name the other agents' global skills directories;
/// anything else is a directory path, with a leading `~` expanded.
fn resolve_source(spec: &str, home: Option<&Path>) -> Result<Source> {
    let agent_dir = match spec {
        "codex" => ".codex",
        "claude" => ".claude",
        _ => return Ok(Source::Dir(crate::config::expand_path(spec))),
    };
    let Some(home) = home else {
        bail!("cannot resolve a home directory for source '{spec}'");
    };
    Ok(Source::Agent {
        name: spec.to_string(),
        dir: home.join(agent_dir).join("skills"),
    })
}

/// Whether discovery already walks `dir` or an ancestor of it: a link from
/// there changes nothing, because the original keeps precedence.
fn under_discovery_root(dir: &Path, roots: &[PathBuf]) -> bool {
    let Ok(dir) = fs::canonicalize(dir) else {
        return false;
    };
    roots
        .iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .any(|root| dir.starts_with(&root))
}

fn run_link(dest: &Path, sources: &[String], dry_run: bool) -> Result<()> {
    let home = crate::config::effective_home_dir();
    let roots = codesmith_agent_runtime::skills::skills_directories(&std::env::current_dir()?);
    let mut plan = LinkPlan::default();
    for spec in sources {
        let source = resolve_source(spec, home.as_deref())?;
        let (label, dir) = match &source {
            Source::Agent { name, dir } => (name.clone(), dir.clone()),
            Source::Dir(dir) => (display_path(dir), dir.clone()),
        };
        if !dir.is_dir() {
            if matches!(source, Source::Agent { .. }) {
                println!(
                    "{label}: {} not found — nothing to link",
                    display_path(&dir)
                );
                continue;
            }
            bail!("{} is not a directory", dir.display());
        }
        match &source {
            Source::Agent { name, dir } => println!("{name} → {}", display_path(dir)),
            Source::Dir(dir) => println!("{}", display_path(dir)),
        }
        if under_discovery_root(&dir, &roots) {
            println!(
                "  note: already scanned by the skill registry — these links are redundant; \
                 on a name conflict the original wins"
            );
        }
        if let Some(root) = git_checkout_root(&dir) {
            eprintln!(
                "warning: {} is inside a git checkout ({}); the skills directory honours \
                 .trusted markers, so markers committed there take effect through these links",
                display_path(&dir),
                display_path(&root)
            );
        }
        let before = plan.links().len();
        plan.push_source(&dir, dest)?;
        let links = &plan.links()[before..];
        if links.is_empty() {
            println!("  no skills found");
        }
        for link in links {
            print_link(link, dry_run);
        }
    }
    for warning in plan.warnings() {
        eprintln!("warning: {warning}");
    }
    print_summary(&plan, dest, dry_run)
}

fn print_link(link: &PlannedLink, dry_run: bool) {
    match &link.action {
        LinkAction::Create => println!(
            "  {} {} → {}",
            if dry_run { "would link" } else { "linked" },
            link.name,
            display_path(&link.target)
        ),
        LinkAction::AlreadyLinked => println!("  already linked {}", link.name),
        LinkAction::Skipped(reason) => println!("  skipped {}: {reason}", link.name),
    }
}

fn print_summary(plan: &LinkPlan, dest: &Path, dry_run: bool) -> Result<()> {
    let linked = plan.apply(dest, dry_run)?;
    let rest = plan
        .links()
        .iter()
        .filter(|link| link.action != LinkAction::Create)
        .count();
    let dest = display_path(dest);
    if plan.links().is_empty() {
        println!("no skills found");
    } else if linked == 0 {
        println!("nothing to link — {rest} already linked or skipped in {dest}");
    } else if dry_run {
        println!(
            "nothing written — re-run without --dry-run to link {linked} skill(s) into {dest}"
        );
    } else {
        let detail = if rest > 0 {
            format!(" ({rest} already linked or skipped)")
        } else {
            String::new()
        };
        println!("linked {linked} skill(s) into {dest}{detail}");
    }
    Ok(())
}

fn run_unlink(dest: &Path, names: &[String], dry_run: bool) -> Result<()> {
    let mut skipped = Vec::new();
    let mut unlinked = 0usize;
    for (name, outcome) in unlink(dest, names, dry_run)? {
        let line = match outcome {
            UnlinkOutcome::Removed => {
                unlinked += 1;
                format!("unlinked {name}")
            }
            UnlinkOutcome::WouldRemove => {
                unlinked += 1;
                format!("would unlink {name}")
            }
            UnlinkOutcome::NotSymlink => {
                skipped.push(name.clone());
                format!("skipped {name}: not a symlink")
            }
            UnlinkOutcome::NotFound => {
                skipped.push(name.clone());
                format!("skipped {name}: not found in {}", display_path(dest))
            }
        };
        println!("{line}");
    }
    // Every requested name was skipped: nothing was unlinked, and a 0 here
    // read as success to a script (IT round 1, SKILL-03). A mixed run that
    // did unlink something stays a 0 — its skipped lines name what was left.
    if unlinked == 0 && !skipped.is_empty() {
        anyhow::bail!("nothing unlinked — skipped: {}", skipped.join(", "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_resolve_to_agent_directories_or_paths() {
        let home = Path::new("/home/tester");
        for (spec, agent_dir) in [("codex", ".codex"), ("claude", ".claude")] {
            assert_eq!(
                resolve_source(spec, Some(home)).unwrap(),
                Source::Agent {
                    name: spec.to_string(),
                    dir: home.join(agent_dir).join("skills"),
                }
            );
        }
        assert_eq!(
            resolve_source("/opt/shared/skills", Some(home)).unwrap(),
            Source::Dir(PathBuf::from("/opt/shared/skills"))
        );
        assert!(resolve_source("codex", None).is_err());
    }

    #[test]
    fn a_directory_discovery_already_walks_is_recognised() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("claude").join("skills");
        fs::create_dir_all(root.join("nested")).unwrap();
        let plain = tmp.path().join("elsewhere");
        fs::create_dir_all(&plain).unwrap();
        let roots = vec![root.clone()];

        assert!(under_discovery_root(&root, &roots));
        assert!(under_discovery_root(&root.join("nested"), &roots));
        assert!(!under_discovery_root(&plain, &roots));
        assert!(!under_discovery_root(&tmp.path().join("missing"), &roots));
    }

    /// SKILL-03: the non-zero answer is for a run where every name was
    /// skipped. A run that unlinked something succeeds even when another
    /// name was skipped — it used to bail with "nothing unlinked" after the
    /// removal had already happened.
    #[cfg(unix)]
    #[test]
    fn unlink_fails_only_when_nothing_was_unlinked() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path();
        let target = tmp.path().join("target");
        fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, dest.join("linked")).unwrap();
        fs::create_dir_all(dest.join("real")).unwrap();

        run_unlink(
            dest,
            &["linked".into(), "real".into(), "missing".into()],
            false,
        )
        .expect("a run that unlinked something is not an error");
        assert!(!dest.join("linked").exists(), "the symlink was removed");
        assert!(dest.join("real").is_dir(), "a real directory is kept");

        let err = run_unlink(dest, &["real".into(), "missing".into()], false)
            .expect_err("a run that unlinked nothing is an error");
        assert!(format!("{err:#}").contains("nothing unlinked"), "{err:#}");
    }
}
