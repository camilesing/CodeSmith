//! Symlink skills from other agents' directories — or any directory — into
//! CodeSmith's skills directory, one link per skill.
//!
//! Discovery already follows symlinked skill directories, so a link is the
//! whole mechanism: nothing here teaches the registry a new root. Each skill
//! found under the source (nested `<vendor>/<skill>/SKILL.md` layouts
//! included) becomes `<skills_dir>/<skill directory name>`, pointing at the
//! skill's real directory; a source that is a skill directory itself
//! contributes that one skill.
//!
//! Known limitations (recorded beside the behaviour it owns):
//!
//! - Links are absolute. Moving the source directory — or the home directory
//!   it lives under — breaks them, and re-running the link does not re-point
//!   them: the stale link is an entry at the link path, so it is skipped and
//!   reported. Remove it with [`unlink`] first, then link again.
//! - A link never overwrites and never shadows: an entry already at the link
//!   path, or a skill already discovered in the skills directory under the
//!   same frontmatter name, is skipped and reported. Conflicts with skills in
//!   *other* discovery roots still follow the registry's precedence order.
//! - `/skill uninstall`, `/skill trust` and `/skill update` refuse a skill
//!   whose real directory lies outside the skills directory, so a linked
//!   skill is removed with [`unlink`], never with `/skill uninstall`.
//! - The skills directory honours `.trusted` markers. A link into a directory
//!   other people can write — a cloned repository, say — lets a marker
//!   committed there pre-trust that skill's shell snippets;
//!   [`git_checkout_root`] names the case so the caller can warn.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::{Skill, SkillRegistry, install};

/// What the linker does with one skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkAction {
    /// Nothing is at the link path; applying creates it.
    Create,
    /// The link path is already a symlink to this skill's real directory.
    AlreadyLinked,
    /// Not linked, with the reason.
    Skipped(String),
}

/// One skill's link decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedLink {
    /// Link name: the skill directory's basename.
    pub name: String,
    /// `<dest>/<name>`.
    pub link: PathBuf,
    /// The skill's real (canonical) directory.
    pub target: PathBuf,
    /// What applying does.
    pub action: LinkAction,
}

/// Every source of one `link` run, planned in full before anything is written
/// so a dry run and the real run reach the same decisions.
#[derive(Debug, Default)]
pub struct LinkPlan {
    links: Vec<PlannedLink>,
    warnings: Vec<String>,
    /// Link names an earlier source claimed in this run.
    claimed: HashSet<String>,
    /// Frontmatter names the links planned so far will serve. Two skills
    /// under one name in the skills directory are settled by path order, so
    /// a later one is refused exactly like a name the directory serves.
    claimed_skill_names: HashSet<String>,
}

impl LinkPlan {
    /// Decide what `source` contributes. Call once per source, in order.
    pub fn push_source(&mut self, source: &Path, dest: &Path) -> Result<()> {
        if !source.is_dir() {
            bail!("{} is not a directory", source.display());
        }
        // Resolved before discovery, so a source with no basename of its own
        // — `.` from inside a skill directory, a path ending in `..` — still
        // gives its one skill a real directory name to link under.
        let source = fs::canonicalize(source)
            .with_context(|| format!("failed to resolve {}", source.display()))?;
        let registry = source_registry(&source);
        self.warnings.extend(registry.warnings().iter().cloned());
        // Names the skills directory already serves. Same root, so a second
        // skill under one name is settled by path order rather than by the
        // registry's root precedence — refuse instead of letting a link
        // quietly win.
        let served = SkillRegistry::discover(dest);
        let taken_names: HashSet<&str> = served
            .list()
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();

        for skill in registry.list() {
            let Some(dir) = skill.path.parent() else {
                continue;
            };
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                self.warnings.push(format!(
                    "skipped {}: the directory has no name to link under",
                    dir.display()
                ));
                continue;
            };
            let link = dest.join(name);
            let target = fs::canonicalize(dir)
                .with_context(|| format!("failed to resolve {}", dir.display()))?;
            let action = decide(
                name,
                &link,
                &target,
                &skill.name,
                &self.claimed,
                &self.claimed_skill_names,
                &taken_names,
            );
            if !matches!(action, LinkAction::Skipped(_)) {
                self.claimed.insert(name.to_string());
                self.claimed_skill_names.insert(skill.name.clone());
            }
            self.links.push(PlannedLink {
                name: name.to_string(),
                link,
                target,
                action,
            });
        }
        Ok(())
    }

    /// Create the planned links and return how many were created. `dry_run`
    /// answers the same count without writing.
    pub fn apply(&self, dest: &Path, dry_run: bool) -> Result<usize> {
        let creates: Vec<&PlannedLink> = self
            .links
            .iter()
            .filter(|link| link.action == LinkAction::Create)
            .collect();
        if dry_run || creates.is_empty() {
            return Ok(creates.len());
        }
        fs::create_dir_all(dest).with_context(|| format!("failed to create {}", dest.display()))?;
        for link in &creates {
            // `symlink` fails when the path is taken, so a plan gone stale
            // between planning and applying still cannot overwrite.
            symlink_dir(&link.target, &link.link)
                .with_context(|| format!("failed to link {}", link.link.display()))?;
        }
        Ok(creates.len())
    }

    /// Every decision, in source order.
    #[must_use]
    pub fn links(&self) -> &[PlannedLink] {
        &self.links
    }

    /// Discovery warnings from the sources — why a skill was not linkable.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// The skills a source contributes: everything discovered under it, or the
/// source alone when it is a skill directory itself. Discovery only walks a
/// root's children, and never descends into a skill — a fixture nested in
/// the source skill is not a skill of its own here either.
fn source_registry(source: &Path) -> SkillRegistry {
    let root_skill = source.join("SKILL.md");
    let Ok(content) = fs::read_to_string(&root_skill) else {
        return SkillRegistry::discover(source);
    };
    let mut registry = SkillRegistry::default();
    match SkillRegistry::parse_skill(&root_skill, &content) {
        Ok(skill) => registry.skills.push(Skill {
            path: root_skill,
            ..skill
        }),
        Err(reason) => registry.push_warning(format!(
            "Failed to parse {}: {reason}",
            root_skill.display()
        )),
    }
    registry
}

/// Settle one skill: what sits at the link path decides first, then the
/// names this run and the skills directory already hold.
fn decide(
    name: &str,
    link: &Path,
    target: &Path,
    skill_name: &str,
    claimed: &HashSet<String>,
    claimed_skill_names: &HashSet<String>,
    taken_names: &HashSet<&str>,
) -> LinkAction {
    if name.starts_with('.') {
        return LinkAction::Skipped("hidden names are skipped by discovery".into());
    }
    match fs::symlink_metadata(link) {
        Ok(meta) => {
            if meta.file_type().is_symlink() && fs::read_link(link).is_ok_and(|t| t == target) {
                LinkAction::AlreadyLinked
            } else {
                LinkAction::Skipped(format!(
                    "{} already exists — not overwriting",
                    link.display()
                ))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if claimed.contains(name) {
                LinkAction::Skipped("already linked from an earlier source".into())
            } else if claimed_skill_names.contains(skill_name) {
                LinkAction::Skipped(format!(
                    "a skill named '{skill_name}' is linked from an earlier source"
                ))
            } else if taken_names.contains(skill_name) {
                LinkAction::Skipped(format!(
                    "a skill named '{skill_name}' already exists in the skills directory"
                ))
            } else {
                LinkAction::Create
            }
        }
        Err(err) => LinkAction::Skipped(format!("cannot inspect {}: {err}", link.display())),
    }
}

/// What `unlink` did with one name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnlinkOutcome {
    Removed,
    /// `dry_run` kept it.
    WouldRemove,
    /// Something other than a symlink sits there — left alone.
    NotSymlink,
    NotFound,
}

/// Remove skill symlinks by name. Anything that is not a symlink — a real
/// skill directory above all — is refused, and the skill it points at is
/// never touched.
pub fn unlink(
    dest: &Path,
    names: &[String],
    dry_run: bool,
) -> Result<Vec<(String, UnlinkOutcome)>> {
    // Validate everything before removing anything: a bad name must not
    // leave the names before it removed.
    for name in names {
        install::validate_skill_name_segment(name)?;
    }
    let mut outcomes = Vec::with_capacity(names.len());
    for name in names {
        let link = dest.join(name);
        let outcome = match fs::symlink_metadata(&link) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if dry_run {
                    UnlinkOutcome::WouldRemove
                } else {
                    remove_symlink(&link)
                        .with_context(|| format!("failed to remove {}", link.display()))?;
                    UnlinkOutcome::Removed
                }
            }
            Ok(_) => UnlinkOutcome::NotSymlink,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => UnlinkOutcome::NotFound,
            Err(err) => {
                return Err(err).with_context(|| format!("failed to inspect {}", link.display()));
            }
        };
        outcomes.push((name.clone(), outcome));
    }
    Ok(outcomes)
}

/// The nearest ancestor of `dir` that is a git checkout root (holds a `.git`),
/// if any. Lets the caller warn before linking a repository's skills.
#[must_use]
pub fn git_checkout_root(dir: &Path) -> Option<PathBuf> {
    // Resolved first: a relative source's own ancestors stop at the working
    // directory, so a checkout above it would go unseen.
    let dir = fs::canonicalize(dir).ok()?;
    dir.ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

#[cfg(unix)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink_dir(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

/// Remove a symlink to a directory without touching what it points at.
#[cfg(unix)]
fn remove_symlink(link: &Path) -> std::io::Result<()> {
    fs::remove_file(link)
}

#[cfg(windows)]
fn remove_symlink(link: &Path) -> std::io::Result<()> {
    fs::remove_dir(link)
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_skill(root: &Path, dir: &str, name: &str) -> PathBuf {
        let skill_dir = root.join(dir);
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: test\n---\nbody\n"),
        )
        .unwrap();
        skill_dir
    }

    fn action<'a>(plan: &'a LinkPlan, name: &str) -> &'a LinkAction {
        &plan
            .links()
            .iter()
            .find(|link| link.name == name)
            .unwrap_or_else(|| panic!("{name} planned: {:?}", plan.links()))
            .action
    }

    #[test]
    fn links_every_discovered_skill_under_its_directory_name() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("codex-skills");
        let flat = write_skill(&source, "review", "review");
        let nested = write_skill(&source, "vendor/deploy", "deploy");
        fs::create_dir_all(source.join("notes")).unwrap();
        let broken = source.join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(
            broken.join("SKILL.md"),
            "---\ndescription: no name\n---\nbody\n",
        )
        .unwrap();
        let hidden = write_skill(&tmp.path().join("src"), ".hidden-skill", "hidden");
        let dest = tmp.path().join("skills");

        let mut plan = LinkPlan::default();
        plan.push_source(&source, &dest).unwrap();
        plan.push_source(&hidden, &dest).unwrap();

        assert_eq!(action(&plan, "deploy"), &LinkAction::Create);
        assert_eq!(action(&plan, "review"), &LinkAction::Create);
        assert_eq!(
            action(&plan, ".hidden-skill"),
            &LinkAction::Skipped("hidden names are skipped by discovery".into())
        );
        let deploy = plan
            .links()
            .iter()
            .find(|link| link.name == "deploy")
            .unwrap();
        assert_eq!(deploy.link, dest.join("deploy"));
        assert_eq!(deploy.target, fs::canonicalize(&nested).unwrap());
        assert_eq!(plan.warnings().len(), 1, "{:?}", plan.warnings());
        assert!(
            plan.warnings()[0].contains("broken"),
            "the parse warning names the skill: {:?}",
            plan.warnings()
        );

        // Planning and a dry run write nothing.
        assert!(!dest.exists());
        assert_eq!(plan.apply(&dest, true).unwrap(), 2);
        assert!(!dest.exists());

        // The real run makes the skills discoverable where a session looks.
        assert_eq!(plan.apply(&dest, false).unwrap(), 2);
        // macOS keeps its temp directories behind the `/var` →
        // `/private/var` link: the target is canonical, so compare like with
        // like.
        assert_eq!(
            fs::read_link(dest.join("review")).unwrap(),
            fs::canonicalize(&flat).unwrap()
        );
        let linked = SkillRegistry::discover(&dest);
        let names: Vec<&str> = linked
            .list()
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(names, vec!["deploy", "review"]);
    }

    #[test]
    fn relinking_is_idempotent_and_never_overwrites() {
        let tmp = TempDir::new().unwrap();
        let source = tmp.path().join("src");
        let dest = tmp.path().join("skills");
        let review = write_skill(&source, "review", "review");
        write_skill(&dest, "deploy", "deploy");
        write_skill(&dest, "pdf", "pdf");
        let elsewhere = write_skill(&tmp.path().join("elsewhere"), "audit", "audit");
        write_skill(&source, "audit", "audit");
        write_skill(&source, "codex-pdf", "pdf");
        // A different skill under a directory name the skills directory uses.
        write_skill(&source, "deploy", "deploy-from-codex");
        symlink_dir(&elsewhere, &dest.join("audit")).unwrap();

        let mut plan = LinkPlan::default();
        plan.push_source(&source, &dest).unwrap();

        assert_eq!(action(&plan, "review"), &LinkAction::Create);
        // A real skill directory at the link path is never replaced.
        assert!(matches!(
            action(&plan, "deploy"),
            LinkAction::Skipped(reason) if reason.contains("already exists")
        ));
        // A link that points somewhere else is somebody's choice: left alone.
        assert!(matches!(
            action(&plan, "audit"),
            LinkAction::Skipped(reason) if reason.contains("already exists")
        ));
        // Another directory name under a taken frontmatter name would win
        // the skills directory by path order.
        assert!(matches!(
            action(&plan, "codex-pdf"),
            LinkAction::Skipped(reason) if reason.contains("a skill named 'pdf'")
        ));

        assert_eq!(plan.apply(&dest, false).unwrap(), 1);
        assert_eq!(
            fs::read_link(dest.join("review")).unwrap(),
            fs::canonicalize(&review).unwrap()
        );
        assert_eq!(fs::read_link(dest.join("audit")).unwrap(), elsewhere);

        let mut again = LinkPlan::default();
        again.push_source(&source, &dest).unwrap();
        assert_eq!(action(&again, "review"), &LinkAction::AlreadyLinked);
        assert_eq!(again.apply(&dest, false).unwrap(), 0);
        for kept in ["deploy", "pdf"] {
            assert!(
                fs::read_to_string(dest.join(kept).join("SKILL.md"))
                    .unwrap()
                    .contains(&format!("name: {kept}")),
                "{kept} is untouched"
            );
        }
    }

    #[test]
    fn one_skill_reached_from_two_sources_is_linked_once() {
        let tmp = TempDir::new().unwrap();
        let real = write_skill(&tmp.path().join("real"), "foo", "foo");
        let (first, second) = (tmp.path().join("a"), tmp.path().join("b"));
        for source in [&first, &second] {
            fs::create_dir_all(source).unwrap();
            symlink_dir(&real, &source.join("foo")).unwrap();
        }
        let dest = tmp.path().join("skills");

        let mut plan = LinkPlan::default();
        plan.push_source(&first, &dest).unwrap();
        plan.push_source(&second, &dest).unwrap();

        assert_eq!(action(&plan, "foo"), &LinkAction::Create);
        assert_eq!(plan.links().len(), 2, "{:?}", plan.links());
        assert_eq!(
            plan.links()[1].action,
            LinkAction::Skipped("already linked from an earlier source".into())
        );
        // The link points at the real directory, not at the source's own link.
        assert_eq!(plan.links()[0].target, fs::canonicalize(&real).unwrap());
    }

    #[test]
    fn a_source_that_is_one_skill_links_that_skill() {
        let tmp = TempDir::new().unwrap();
        let skill = write_skill(&tmp.path().join("src"), "my-skill", "my-skill");
        write_skill(&skill, "examples", "example-fixture");
        let dest = tmp.path().join("skills");

        let mut plan = LinkPlan::default();
        plan.push_source(&skill, &dest).unwrap();

        assert_eq!(plan.links().len(), 1, "{:?}", plan.links());
        assert_eq!(action(&plan, "my-skill"), &LinkAction::Create);
        assert_eq!(plan.links()[0].target, fs::canonicalize(&skill).unwrap());
    }

    /// Two directories under one frontmatter name — from two sources, or one:
    /// the second would shadow the first by path order, so it is skipped and
    /// reported like a name the skills directory already serves (OCR review
    /// 2026-12-09: both were linked).
    #[test]
    fn a_frontmatter_name_linked_in_this_run_is_not_linked_twice() {
        let tmp = TempDir::new().unwrap();
        let (first, second) = (tmp.path().join("a"), tmp.path().join("b"));
        write_skill(&first, "deploy", "ship");
        write_skill(&second, "release", "ship");
        let dest = tmp.path().join("skills");

        let mut plan = LinkPlan::default();
        plan.push_source(&first, &dest).unwrap();
        plan.push_source(&second, &dest).unwrap();

        assert_eq!(action(&plan, "deploy"), &LinkAction::Create);
        assert_eq!(
            action(&plan, "release"),
            &LinkAction::Skipped("a skill named 'ship' is linked from an earlier source".into())
        );
        assert_eq!(plan.apply(&dest, false).unwrap(), 1);
        let linked = SkillRegistry::discover(&dest);
        assert_eq!(linked.list().len(), 1, "one skill under the name");
    }

    /// A source spelled without a basename of its own — `.` on the command
    /// line reads the same as a path ending in `..` — still links its one
    /// skill under the directory's real name (OCR review 2026-12-09: it was
    /// skipped with a "not valid UTF-8" warning, and the run exited 0).
    #[test]
    fn a_source_with_no_basename_of_its_own_links_under_its_real_name() {
        let tmp = TempDir::new().unwrap();
        let skill = write_skill(&tmp.path().join("src"), "my-skill", "my-skill");
        fs::create_dir_all(skill.join("sub")).unwrap();
        let dest = tmp.path().join("skills");
        let dot_spelling = skill.join("sub").join("..");
        assert!(
            dot_spelling.file_name().is_none(),
            "the fixture names the directory the way `.` does"
        );

        let mut plan = LinkPlan::default();
        plan.push_source(&dot_spelling, &dest).unwrap();

        assert!(plan.warnings().is_empty(), "{:?}", plan.warnings());
        assert_eq!(plan.links().len(), 1, "{:?}", plan.links());
        assert_eq!(action(&plan, "my-skill"), &LinkAction::Create);
        assert_eq!(plan.links()[0].target, fs::canonicalize(&skill).unwrap());
    }

    /// A source given relative to the working directory: its own ancestors
    /// stop there, so a checkout above it goes unseen unless the path is
    /// resolved first (OCR review 2026-12-09).
    #[test]
    fn git_checkout_root_sees_the_checkout_above_a_relative_source() {
        use std::path::Component;

        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        let skills = project.join("skills");
        fs::create_dir_all(&skills).unwrap();

        // The same directory, spelled from the working directory.
        let cwd = std::env::current_dir().unwrap();
        let ups = std::iter::repeat_n(std::ffi::OsStr::new(".."), cwd.components().count());
        let downs = skills.components().filter_map(|component| match component {
            Component::RootDir => None,
            component => Some(component.as_os_str()),
        });
        let relative = PathBuf::from_iter(ups.chain(downs));
        assert!(
            relative.is_relative() && relative.is_dir(),
            "{}",
            relative.display()
        );

        assert_eq!(
            git_checkout_root(&relative),
            Some(fs::canonicalize(&project).unwrap())
        );
    }

    #[test]
    fn unlink_removes_symlinks_only() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("skills");
        let source = tmp.path().join("src");
        write_skill(&dest, "deploy", "deploy");
        let review = write_skill(&source, "review", "review");
        symlink_dir(&review, &dest.join("review")).unwrap();
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };

        let outcomes = unlink(&dest, &names(&["review", "deploy", "missing"]), true).unwrap();
        assert_eq!(
            outcomes,
            vec![
                ("review".to_string(), UnlinkOutcome::WouldRemove),
                ("deploy".to_string(), UnlinkOutcome::NotSymlink),
                ("missing".to_string(), UnlinkOutcome::NotFound),
            ]
        );
        assert!(
            fs::symlink_metadata(dest.join("review")).is_ok(),
            "dry run keeps it"
        );

        let outcomes = unlink(&dest, &names(&["review", "deploy"]), false).unwrap();
        assert_eq!(
            outcomes,
            vec![
                ("review".to_string(), UnlinkOutcome::Removed),
                ("deploy".to_string(), UnlinkOutcome::NotSymlink),
            ]
        );
        assert!(
            fs::symlink_metadata(dest.join("review")).is_err(),
            "the link is gone"
        );
        assert!(
            review.join("SKILL.md").exists(),
            "the skill it pointed at survives"
        );
        assert!(
            dest.join("deploy").join("SKILL.md").exists(),
            "a real skill survives"
        );

        // A name that would leave the directory is refused before anything
        // is removed.
        symlink_dir(&review, &dest.join("review")).unwrap();
        assert!(unlink(&dest, &names(&["review", "../outside"]), false).is_err());
        assert!(
            fs::symlink_metadata(dest.join("review")).is_ok(),
            "nothing removed"
        );
    }

    #[test]
    fn git_checkout_root_finds_the_nearest_checkout() {
        let tmp = TempDir::new().unwrap();
        let project = tmp.path().join("project");
        fs::create_dir_all(project.join(".git")).unwrap();
        let skills = project.join("skills");
        fs::create_dir_all(&skills).unwrap();
        let plain = tmp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();

        // The root comes back resolved, like the link targets do (macOS
        // keeps its temp directories behind the `/var` link).
        assert_eq!(
            git_checkout_root(&skills),
            Some(fs::canonicalize(&project).unwrap())
        );
        assert_eq!(git_checkout_root(&plain), None);
    }
}
