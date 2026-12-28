//! `cargo steward skill`: installs the agent skill that teaches AI coding
//! agents (Claude Code, Codex) how to work with cargo-steward. The skill is
//! compiled in, so every installed binary carries the matching version.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The skill, `skills/cargo-steward/SKILL.md` in the repository.
pub const SKILL: &str = include_str!("../skills/cargo-steward/SKILL.md");

const REFERENCE: &str = "references/operations.md";
const OPERATIONS: &str = include_str!("../skills/cargo-steward/references/operations.md");

/// The directory name agents look the skill up by.
const NAME: &str = "cargo-steward";

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Install the skill for each agent found (Claude Code: ~/.claude/skills,
    /// Codex: ~/.codex/skills, shared agents: ~/.agents/skills), or into the
    /// given skills directories
    Install {
        /// A skills directory to install into, instead of the detected ones
        /// (repeatable)
        #[arg(long = "dir", value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
    /// Remove the skill from the detected (or given) skills directories
    Uninstall {
        #[arg(long = "dir", value_name = "DIR")]
        dirs: Vec<PathBuf>,
    },
    /// Show where the skill is installed and whether it's current
    Status,
    /// Print the skill entrypoint
    Show,
}

pub fn run(args: &Args) -> Result<()> {
    match &args.command {
        Command::Install { dirs } => {
            let dirs = targets(dirs)?;
            for dir in &dirs {
                let path = install(dir)?;
                println!("Installed {}", path.display());
            }
            println!("Agents load it in their next session.");
        }
        Command::Uninstall { dirs } => {
            for dir in targets(dirs)? {
                if uninstall(&dir)? {
                    println!("Removed {}", dir.join(NAME).display());
                }
            }
        }
        Command::Status => {
            let found = detected();
            if found.is_empty() {
                println!("No agent skills directory found (~/.claude, ~/.codex, or ~/.agents).");
            }
            for dir in found {
                let skill = dir.join(NAME);
                let file = skill.join("SKILL.md");
                let state = match fs::read_to_string(&file) {
                    Ok(text) if text == SKILL && reference_current(&skill) => "installed, current",
                    Ok(_) => "installed, out of date (run `cargo steward skill install`)",
                    Err(_) => "not installed",
                };
                println!("{}: {state}", file.display());
            }
        }
        Command::Show => print!("{SKILL}"),
    }
    Ok(())
}

/// The given directories, or those of the agents installed here.
fn targets(given: &[PathBuf]) -> Result<Vec<PathBuf>> {
    if !given.is_empty() {
        return Ok(given.to_vec());
    }
    let found = detected();
    if found.is_empty() {
        bail!(
            "found neither ~/.claude, ~/.codex, nor ~/.agents; pass the agent's skills directory with --dir"
        );
    }
    Ok(found)
}

/// Skills directories of the agents whose config directories exist: Claude
/// Code's `~/.claude` (and `$CLAUDE_CONFIG_DIR` when that points elsewhere),
/// Codex's `~/.codex` (and `$CODEX_HOME`), and shared agent skills under
/// `~/.agents`.
fn detected() -> Vec<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let var = |name: &str| {
        env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let candidates = [
        var("CLAUDE_CONFIG_DIR"),
        home.as_ref().map(|h| h.join(".claude")),
        var("CODEX_HOME"),
        home.as_ref().map(|h| h.join(".codex")),
        home.as_ref().map(|h| h.join(".agents")),
    ];
    detected_from(candidates.into_iter().flatten())
}

fn detected_from(candidates: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    for dir in candidates {
        if !dir.is_dir() {
            continue;
        }
        let skills = dir.join("skills");
        let resolved = crate::proxy::route::resolve(&skills);
        if !seen.contains(&resolved) {
            seen.push(resolved);
            dirs.push(skills);
        }
    }
    dirs
}

fn reference_current(dir: &Path) -> bool {
    fs::read_to_string(dir.join(REFERENCE)).is_ok_and(|text| text == OPERATIONS)
}

// The skill root and its contents may point into a source checkout.
fn check_paths(dir: &Path) -> Result<()> {
    for path in [
        dir.to_owned(),
        dir.join("SKILL.md"),
        dir.join("references"),
        dir.join(REFERENCE),
    ] {
        if path.is_symlink() {
            bail!("{} is a symlink; leaving it", path.display());
        }
    }
    Ok(())
}

/// Publish the entrypoint only after its reference is in place.
fn install(skills_dir: &Path) -> Result<PathBuf> {
    let dir = skills_dir.join(NAME);
    check_paths(&dir)?;
    let references = dir.join("references");
    fs::create_dir_all(&references)
        .with_context(|| format!("creating {}", references.display()))?;
    crate::config::write_atomic(&dir.join(REFERENCE), OPERATIONS.as_bytes())?;
    let file = dir.join("SKILL.md");
    crate::config::write_atomic(&file, SKILL.as_bytes())?;
    Ok(file)
}

/// Remove the skill, keeping edited references and unrelated files.
fn uninstall(skills_dir: &Path) -> Result<bool> {
    let dir = skills_dir.join(NAME);
    check_paths(&dir)?;
    let file = dir.join("SKILL.md");
    let Ok(text) = fs::read_to_string(&file) else {
        return Ok(false);
    };
    if !text.contains(&format!("name: {NAME}")) {
        bail!("{} isn't cargo-steward's skill; leaving it", file.display());
    }
    fs::remove_file(&file)?;
    if reference_current(&dir) {
        fs::remove_file(dir.join(REFERENCE))?;
        let _ = fs::remove_dir(dir.join("references"));
    }
    // Only if nothing else was put there.
    let _ = fs::remove_dir(&dir);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skill_has_frontmatter_agents_can_load() {
        let mut lines = SKILL.lines();
        assert_eq!(lines.next(), Some("---"));
        assert_eq!(lines.next(), Some("name: cargo-steward"));
        let description = lines.next().unwrap_or_default();
        assert!(
            description.starts_with("description: Use when"),
            "{description}"
        );
        assert!(SKILL[3..].contains("\n---\n"));
    }

    #[test]
    fn every_command_the_skill_mentions_exists() {
        use clap::CommandFactory;
        let cli = crate::Cli::command();
        let known: Vec<&str> = cli.get_subcommands().map(|c| c.get_name()).collect();
        for word in [SKILL, OPERATIONS]
            .into_iter()
            .flat_map(|doc| doc.split("cargo steward ").skip(1))
        {
            let command = word
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .next()
                .unwrap_or_default();
            if command.is_empty() {
                continue;
            }
            assert!(
                known.contains(&command),
                "the skill mentions `cargo steward {command}`"
            );
        }
    }

    #[test]
    fn installs_and_uninstalls_without_touching_other_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let skills = tmp.path().join("skills");
        fs::create_dir_all(skills.join("other")).unwrap();
        fs::write(skills.join("other/SKILL.md"), "---\nname: other\n---\n").unwrap();

        let file = install(&skills).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), SKILL);
        assert!(uninstall(&skills).unwrap());
        assert!(!skills.join(NAME).exists());
        assert!(skills.join("other/SKILL.md").exists());
        assert!(!uninstall(&skills).unwrap());

        // Someone else's skill under the same name is left alone.
        fs::create_dir_all(skills.join(NAME)).unwrap();
        fs::write(skills.join(NAME).join("SKILL.md"), "---\nname: mine\n---\n").unwrap();
        assert!(uninstall(&skills).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn detected_deduplicates_alias_config_dirs_before_skills_dir_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().canonicalize().unwrap().join(".claude");
        fs::create_dir(&real).unwrap();
        let alias = tmp.path().join("claude-link");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert_eq!(detected_from([alias.clone(), real]), [alias.join("skills")]);
    }
}
