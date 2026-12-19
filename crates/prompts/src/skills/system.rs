//! System-skill installer: bundles first-party skills and auto-installs them
//! on first launch.

use std::fs;
use std::path::Path;

const BUNDLED_SKILL_VERSION: &str = "5";
const SKILL_CREATOR_BODY: &str = include_str!("../../assets-root/skills/skill-creator/SKILL.md");
const DELEGATE_BODY: &str = include_str!("../../assets-root/skills/delegate/SKILL.md");
const V4_BEST_PRACTICES_BODY: &str =
    include_str!("../../assets-root/skills/v4-best-practices/SKILL.md");
const PLUGIN_CREATOR_BODY: &str = include_str!("../../assets-root/skills/plugin-creator/SKILL.md");
const SKILL_INSTALLER_BODY: &str =
    include_str!("../../assets-root/skills/skill-installer/SKILL.md");
const MCP_BUILDER_BODY: &str = include_str!("../../assets-root/skills/mcp-builder/SKILL.md");
const DOCUMENTS_BODY: &str = include_str!("../../assets-root/skills/documents/SKILL.md");
const PRESENTATIONS_BODY: &str = include_str!("../../assets-root/skills/presentations/SKILL.md");
const SPREADSHEETS_BODY: &str = include_str!("../../assets-root/skills/spreadsheets/SKILL.md");
const PDF_BODY: &str = include_str!("../../assets-root/skills/pdf/SKILL.md");
const FEISHU_BODY: &str = include_str!("../../assets-root/skills/feishu/SKILL.md");
const IMPROVE_FROM_TRACES_BODY: &str =
    include_str!("../../assets-root/skills/improve-from-traces/SKILL.md");
const RATCHET_BODY: &str = include_str!("../../assets-root/skills/ratchet/SKILL.md");

struct BundledSkill {
    name: &'static str,
    body: &'static str,
    introduced_in: u32,
}

const BUNDLED_SKILLS: &[BundledSkill] = &[
    BundledSkill {
        name: "skill-creator",
        body: SKILL_CREATOR_BODY,
        introduced_in: 1,
    },
    BundledSkill {
        name: "delegate",
        body: DELEGATE_BODY,
        introduced_in: 2,
    },
    BundledSkill {
        name: "v4-best-practices",
        body: V4_BEST_PRACTICES_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "plugin-creator",
        body: PLUGIN_CREATOR_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "skill-installer",
        body: SKILL_INSTALLER_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "mcp-builder",
        body: MCP_BUILDER_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "documents",
        body: DOCUMENTS_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "presentations",
        body: PRESENTATIONS_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "spreadsheets",
        body: SPREADSHEETS_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "pdf",
        body: PDF_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "feishu",
        body: FEISHU_BODY,
        introduced_in: 3,
    },
    BundledSkill {
        name: "improve-from-traces",
        body: IMPROVE_FROM_TRACES_BODY,
        introduced_in: 4,
    },
    BundledSkill {
        name: "ratchet",
        body: RATCHET_BODY,
        introduced_in: 5,
    },
];

/// Whether a skill name matches one of the bundled first-party skills.
///
/// Used by `/skills` to distinguish user-created skills (which should be
/// surfaced prominently) from the always-installed bundle (which can be
/// rendered compactly when many skills are present).
#[must_use]
pub fn is_bundled_skill_name(name: &str) -> bool {
    BUNDLED_SKILLS.iter().any(|s| s.name == name)
}

/// Attempt to install a single bundled skill into `skills_dir`.
///
/// Whether an existing skill directory looks like one we previously
/// installed: its SKILL.md still carries this skill's frontmatter `name`.
/// A user-authored skill whose directory name collides with a bundled
/// skill keeps its own `name:` and is never treated as ours; so is a
/// `/skill install` install, which redeclares the bundled name but carries
/// the `.installed-from` provenance marker we never write. Known
/// limitation: a hand-written SKILL.md that also redeclares the bundled
/// name is indistinguishable from our install.
fn looks_like_our_install(target_dir: &Path, name: &str) -> bool {
    if target_dir
        .join(super::install::INSTALLED_FROM_MARKER)
        .exists()
    {
        return false;
    }
    fs::read_to_string(target_dir.join("SKILL.md"))
        .is_ok_and(|body| body.contains(&format!("name: {name}")))
}

/// Returns `true` if installation occurred (fresh install or version bump).
/// A symlinked target directory is never written through.
fn install_one(
    skills_dir: &Path,
    skill: &BundledSkill,
    installed_version: Option<&str>,
) -> std::io::Result<bool> {
    let target_dir = skills_dir.join(skill.name);
    let target_file = target_dir.join("SKILL.md");
    // A symlinked skill directory is not ours to write: the bundled body
    // would land in whatever the link points at — another agent's skills
    // directory, when `skill link` created it.
    if fs::symlink_metadata(&target_dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Ok(false);
    }
    let dir_exists = target_dir.exists();
    let installed_number = installed_version.and_then(|value| value.parse::<u32>().ok());

    let should_install = match (installed_version, installed_number, dir_exists) {
        // Fresh install: neither marker nor directory.
        (None, _, false) => true,
        // Newly bundled skill: add it for older system-skill installs.
        // Never clobber a pre-existing (possibly user-authored) directory —
        // a name collision with a personal skill must not overwrite it.
        (Some(_), Some(version), false) if version < skill.introduced_in => true,
        // Version bump for an existing skill: refresh only if the user has
        // not intentionally deleted that skill directory AND the existing
        // SKILL.md still carries this skill's frontmatter name — a
        // user-authored skill that merely collides with a bundled name
        // keeps its own `name:` and must not be overwritten by a refresh.
        (Some(version), _, true)
            if version != BUNDLED_SKILL_VERSION
                && looks_like_our_install(&target_dir, skill.name) =>
        {
            true
        }
        // Every other case: current install, user-deleted dir, or pre-existing
        // user-owned skill without our marker.
        _ => false,
    };

    if should_install {
        fs::create_dir_all(&target_dir)?;
        codesmith_session::primitives::write_atomic(&target_file, skill.body.as_bytes())?;
    }
    Ok(should_install)
}

/// Install bundled system skills into `skills_dir`.
///
/// Behaviour:
/// - Fresh install (no marker, no dir): installs every bundled skill, then
///   writes the version marker.
/// - Version bump (marker present with older version): re-installs any existing
///   bundled skill and installs newly introduced bundled skills.
/// - User deleted a skill dir while marker still present at same version: leaves
///   it gone.
/// - Idempotent: calling twice with no changes is a no-op.
///
/// Errors are I/O errors from the filesystem; the caller should log them but not
/// abort startup.
pub fn install_system_skills(skills_dir: &Path) -> std::io::Result<()> {
    let marker = skills_dir.join(".system-installed-version");

    let installed_version = fs::read_to_string(&marker)
        .ok()
        .map(|s| s.trim().to_string());

    let mut changed = false;
    for skill in BUNDLED_SKILLS {
        changed |= install_one(skills_dir, skill, installed_version.as_deref())?;
    }

    if changed {
        fs::create_dir_all(skills_dir)?;
        codesmith_session::primitives::write_atomic(&marker, BUNDLED_SKILL_VERSION.as_bytes())?;
    }
    Ok(())
}

/// Remove all system skills and the version marker.
///
/// Intended for tests and `deepseek setup --clean`.  Ignores missing files.
#[allow(dead_code)]
pub fn uninstall_system_skills(skills_dir: &Path) -> std::io::Result<()> {
    let marker = skills_dir.join(".system-installed-version");

    for skill in BUNDLED_SKILLS {
        let dir = skills_dir.join(skill.name);
        if dir.exists() {
            fs::remove_dir_all(&dir)?;
        }
    }
    if marker.exists() {
        fs::remove_file(&marker)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn skill_file(tmp: &TempDir, name: &str) -> std::path::PathBuf {
        tmp.path().join(name).join("SKILL.md")
    }

    fn skill_dir(tmp: &TempDir, name: &str) -> std::path::PathBuf {
        tmp.path().join(name)
    }

    fn marker_file(tmp: &TempDir) -> std::path::PathBuf {
        tmp.path().join(".system-installed-version")
    }

    // ── fresh install ─────────────────────────────────────────────────────────

    #[test]
    fn fresh_install_creates_bundled_skills_and_marker() {
        let tmp = TempDir::new().unwrap();
        install_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            assert!(
                skill_file(&tmp, skill.name).exists(),
                "{} SKILL.md should be created",
                skill.name
            );
        }
        assert!(marker_file(&tmp).exists(), "marker should be created");

        let ver = fs::read_to_string(marker_file(&tmp)).unwrap();
        assert_eq!(ver.trim(), BUNDLED_SKILL_VERSION);
    }

    #[test]
    fn fresh_install_skills_parse_for_discovery() {
        let tmp = TempDir::new().unwrap();
        install_system_skills(tmp.path()).unwrap();

        let registry = crate::skills::SkillRegistry::discover(tmp.path());
        assert!(
            registry.warnings().is_empty(),
            "bundled skills should parse cleanly: {:?}",
            registry.warnings()
        );

        for skill in BUNDLED_SKILLS {
            let parsed = registry
                .get(skill.name)
                .unwrap_or_else(|| panic!("{} should be discoverable", skill.name));
            assert!(
                !parsed.description.is_empty(),
                "{} should include model-visible description",
                skill.name
            );
        }
    }

    // ── idempotence ───────────────────────────────────────────────────────────

    #[test]
    fn calling_twice_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        install_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            fs::write(
                skill_file(&tmp, skill.name),
                format!("{}-sentinel", skill.name),
            )
            .unwrap();
        }

        install_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            let body = fs::read_to_string(skill_file(&tmp, skill.name)).unwrap();
            assert_eq!(
                body,
                format!("{}-sentinel", skill.name),
                "second install should not overwrite {}",
                skill.name
            );
        }
    }

    // ── user deleted a directory ──────────────────────────────────────────────

    #[test]
    fn user_deleted_dir_is_not_recreated() {
        let tmp = TempDir::new().unwrap();
        install_system_skills(tmp.path()).unwrap();

        // Simulate user deliberately removing one skill directory.
        fs::remove_dir_all(skill_dir(&tmp, "delegate")).unwrap();

        // Re-launch must NOT recreate the deleted directory.
        install_system_skills(tmp.path()).unwrap();

        assert!(
            !skill_file(&tmp, "delegate").exists(),
            "delegate must not be recreated after user deleted it"
        );
        assert!(
            skill_file(&tmp, "skill-creator").exists(),
            "skill-creator should still be present (not deleted by user)"
        );
    }

    #[test]
    fn user_deleted_all_dirs_are_not_recreated() {
        let tmp = TempDir::new().unwrap();
        install_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            fs::remove_dir_all(skill_dir(&tmp, skill.name)).unwrap();
        }

        install_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            assert!(
                !skill_file(&tmp, skill.name).exists(),
                "{} must not be recreated after user deletion",
                skill.name
            );
        }
    }

    // ── version bump re-installs ──────────────────────────────────────────────

    #[test]
    fn outdated_marker_triggers_reinstall_of_existing_skills() {
        let tmp = TempDir::new().unwrap();

        // Simulate a previous install at a lower version with all skills
        // present. The existing bodies carry each skill's frontmatter name,
        // as real prior bundled installs do — the refresh arm relies on it
        // to tell our installs from user-authored name collisions.
        for skill in BUNDLED_SKILLS {
            fs::create_dir_all(skill_dir(&tmp, skill.name)).unwrap();
            fs::write(
                skill_file(&tmp, skill.name),
                format!(
                    "---\nname: {}\ndescription: old\n---\nold body\n",
                    skill.name
                ),
            )
            .unwrap();
        }
        fs::write(marker_file(&tmp), "0").unwrap(); // older than BUNDLED_SKILL_VERSION

        install_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            let body = fs::read_to_string(skill_file(&tmp, skill.name)).unwrap();
            assert_ne!(
                body,
                format!("old-{}", skill.name),
                "outdated {} should be overwritten",
                skill.name
            );
            assert_eq!(body, skill.body);
        }

        let ver = fs::read_to_string(marker_file(&tmp)).unwrap();
        assert_eq!(ver.trim(), BUNDLED_SKILL_VERSION);
    }

    // ── symlinked skill directories ──────────────────────────────────────────

    /// A version bump must not write through a symlinked skill directory: the
    /// bundled body would replace another agent's `SKILL.md` at the link's
    /// target, which is exactly what `skill link` puts here.
    #[cfg(unix)]
    #[test]
    fn version_bump_does_not_write_through_a_symlinked_skill_dir() {
        let tmp = TempDir::new().unwrap();
        let foreign = tmp.path().join("foreign-skills").join("pdf");
        fs::create_dir_all(&foreign).unwrap();
        let foreign_body = "---\nname: pdf\ndescription: another agent's pdf\n---\nbody\n";
        fs::write(foreign.join("SKILL.md"), foreign_body).unwrap();
        std::os::unix::fs::symlink(&foreign, skill_dir(&tmp, "pdf")).unwrap();
        fs::write(marker_file(&tmp), "0").unwrap(); // older than BUNDLED_SKILL_VERSION

        install_system_skills(tmp.path()).unwrap();

        assert_eq!(
            fs::read_to_string(foreign.join("SKILL.md")).unwrap(),
            foreign_body,
            "the file at the link's target must be left alone"
        );
        assert!(
            fs::symlink_metadata(skill_dir(&tmp, "pdf"))
                .is_ok_and(|meta| meta.file_type().is_symlink()),
            "the link itself stays a link"
        );
        assert_eq!(
            fs::read_to_string(skill_file(&tmp, "delegate")).unwrap(),
            DELEGATE_BODY,
            "the rest of the bundle still upgrades"
        );
    }

    /// A dangling link under a bundled name must not abort the bundle: the
    /// skills after it in the list still install.
    #[cfg(unix)]
    #[test]
    fn a_dangling_link_under_a_bundled_name_does_not_abort_the_bundle() {
        let tmp = TempDir::new().unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("gone"),
            skill_dir(&tmp, BUNDLED_SKILLS[0].name),
        )
        .unwrap();
        fs::write(marker_file(&tmp), "0").unwrap();

        install_system_skills(tmp.path()).unwrap();

        assert!(
            skill_file(&tmp, BUNDLED_SKILLS[1].name).exists(),
            "{} installs after the dangling link",
            BUNDLED_SKILLS[1].name
        );
    }

    // ── partial previous install ─────────────────────────────────────────────

    #[test]
    fn version_bump_adds_skills_introduced_after_marker() {
        let tmp = TempDir::new().unwrap();

        // Simulate state from v2: v1/v2 skills exist, v3 skills do not.
        // The existing bodies carry the skill's frontmatter name, as any
        // real prior bundled install does — the refresh arm relies on it
        // to tell our installs from user-authored name collisions.
        for skill in BUNDLED_SKILLS
            .iter()
            .filter(|skill| skill.introduced_in <= 2)
        {
            fs::create_dir_all(skill_dir(&tmp, skill.name)).unwrap();
            fs::write(
                skill_file(&tmp, skill.name),
                format!(
                    "---\nname: {}\ndescription: old\n---\nold body\n",
                    skill.name
                ),
            )
            .unwrap();
        }
        fs::write(marker_file(&tmp), "2").unwrap();

        install_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            assert_eq!(
                fs::read_to_string(skill_file(&tmp, skill.name)).unwrap(),
                skill.body,
                "{} should be installed or refreshed",
                skill.name
            );
        }
    }

    #[test]
    fn version_bump_does_not_clobber_user_authored_collision() {
        let tmp = TempDir::new().unwrap();

        // A user-authored skill dir whose name collides with a skill the
        // next version bundles (introduced_in > marker version): arm 2
        // used to ignore `dir_exists` and silently overwrote the user's
        // SKILL.md with the bundled body.
        let victim = BUNDLED_SKILLS
            .iter()
            .find(|skill| skill.introduced_in > 2)
            .expect("a skill introduced after v2");
        fs::create_dir_all(skill_dir(&tmp, victim.name)).unwrap();
        fs::write(
            skill_file(&tmp, victim.name),
            "---\nname: my-own\ndescription: user-authored\n---\nbody\n",
        )
        .unwrap();
        fs::write(marker_file(&tmp), "2").unwrap();

        install_system_skills(tmp.path()).unwrap();

        let body = fs::read_to_string(skill_file(&tmp, victim.name)).unwrap();
        assert_eq!(
            body, "---\nname: my-own\ndescription: user-authored\n---\nbody\n",
            "a pre-existing user-owned skill dir must not be overwritten"
        );
    }

    #[test]
    fn version_bump_does_not_overwrite_a_community_install_of_the_same_name() {
        let tmp = TempDir::new().unwrap();

        // A `/skill install` install that landed in a bundled skill's
        // directory name carries exactly that frontmatter name plus the
        // `.installed-from` provenance marker; the refresh read the
        // frontmatter alone and replaced its SKILL.md with the bundled body.
        let victim = BUNDLED_SKILLS
            .iter()
            .find(|skill| skill.introduced_in <= 2)
            .expect("a skill bundled since v2");
        let dir = skill_dir(&tmp, victim.name);
        fs::create_dir_all(&dir).unwrap();
        let installed = format!(
            "---\nname: {}\ndescription: community build\n---\ninstalled body\n",
            victim.name
        );
        fs::write(skill_file(&tmp, victim.name), &installed).unwrap();
        fs::write(
            dir.join(super::super::install::INSTALLED_FROM_MARKER),
            "community",
        )
        .unwrap();
        fs::write(marker_file(&tmp), "2").unwrap();

        install_system_skills(tmp.path()).unwrap();

        let body = fs::read_to_string(skill_file(&tmp, victim.name)).unwrap();
        assert_eq!(
            body, installed,
            "an installed skill with provenance is not ours to refresh"
        );
    }

    #[test]
    fn version_bump_respects_deleted_existing_skill_while_adding_new_skill() {
        let tmp = TempDir::new().unwrap();

        // Simulate v2 where older bundled skills had been deliberately removed
        // before v3 introduced more system skills.
        fs::write(marker_file(&tmp), "2").unwrap();

        install_system_skills(tmp.path()).unwrap();

        assert!(
            !skill_file(&tmp, "skill-creator").exists(),
            "version bump should not recreate deleted skill-creator"
        );
        assert!(
            !skill_file(&tmp, "delegate").exists(),
            "version bump should not recreate deleted delegate"
        );
        for skill in BUNDLED_SKILLS
            .iter()
            .filter(|skill| skill.introduced_in > 2)
        {
            assert!(
                skill_file(&tmp, skill.name).exists(),
                "version bump should install newly introduced {}",
                skill.name
            );
        }
        let ver = fs::read_to_string(marker_file(&tmp)).unwrap();
        assert_eq!(ver.trim(), BUNDLED_SKILL_VERSION);
    }

    // ── uninstall ─────────────────────────────────────────────────────────────

    #[test]
    fn uninstall_removes_bundled_skills_and_marker() {
        let tmp = TempDir::new().unwrap();
        install_system_skills(tmp.path()).unwrap();
        uninstall_system_skills(tmp.path()).unwrap();

        for skill in BUNDLED_SKILLS {
            assert!(
                !skill_file(&tmp, skill.name).exists(),
                "{} should be removed",
                skill.name
            );
        }
        assert!(!marker_file(&tmp).exists(), "marker should be removed");
    }

    #[test]
    fn uninstall_on_clean_dir_is_a_noop() {
        let tmp = TempDir::new().unwrap();
        // Must not panic or error.
        uninstall_system_skills(tmp.path()).unwrap();
    }
}
