//! Skill discovery: `.prax/skills/*/SKILL.md`, frontmatter first.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One discovered skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Directory name (the invocation id).
    pub name: String,
    /// The directory holding `SKILL.md`; resources resolve against it
    /// (the workspace and user layers live under different roots).
    pub dir: PathBuf,
    /// Frontmatter description.
    pub description: String,
    /// Frontmatter `allowed-tools`: tool names the skill may use while
    /// it is active; empty = unrestricted. Surfaced to the model, not
    /// enforced here (enforcement belongs in the policy gate).
    pub allowed_tools: Vec<String>,
    /// The instruction body.
    pub instructions: String,
    /// Supporting files inside the skill directory (paths relative to it).
    pub resources: Vec<String>,
}

/// Discovery failure for one directory entry (non-fatal: bad skills are
/// skipped and reported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillError {
    /// The skill directory name.
    pub name: String,
    /// Why it was skipped.
    pub reason: String,
}

/// Scan `<root>/.prax/skills/*/SKILL.md`. Returns the good skills and
/// the skipped ones (with reasons) — one broken skill never hides the
/// rest.
///
/// This is the single-layer scan; [`discover_layered`] composes the
/// workspace and user layers.
#[must_use]
pub fn discover(root: &Path) -> (BTreeMap<String, Skill>, Vec<SkillError>) {
    let skills_dir = root.join(".prax").join("skills");
    let mut skills = BTreeMap::new();
    let mut errors = Vec::new();
    let Ok(entries) = std::fs::read_dir(&skills_dir) else {
        return (skills, errors); // no skills: valid state
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let manifest = dir.join("SKILL.md");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            errors.push(SkillError {
                name,
                reason: "no SKILL.md".to_owned(),
            });
            continue;
        };
        match parse(&name, &text, &dir) {
            Ok(skill) => {
                skills.insert(name, skill);
            }
            Err(reason) => errors.push(SkillError { name, reason }),
        }
    }
    (skills, errors)
}

/// Scan the workspace layer, then the user layer (`<home>/.prax/skills`).
/// A workspace skill **wins** a name clash: the same-named user skill is
/// shadowed entirely — including its skip reason, since the workspace
/// definition is the authoritative one. A missing home directory is a
/// valid silent state, like an empty workspace.
///
/// Workspace errors come first, user errors second, both in directory
/// order.
#[must_use]
pub fn discover_layered(
    root: &Path,
    home: Option<&Path>,
) -> (BTreeMap<String, Skill>, Vec<SkillError>) {
    let (mut skills, mut errors) = discover(root);
    let Some(home) = home else {
        return (skills, errors);
    };
    if home == root {
        return (skills, errors); // same tree: scanning it twice would double-report
    }
    let (user, user_errors) = discover(home);
    for (name, skill) in user {
        // Workspace wins: only names absent from the workspace layer land.
        if let std::collections::btree_map::Entry::Vacant(slot) = skills.entry(name) {
            slot.insert(skill);
        }
    }
    for error in user_errors {
        if !skills.contains_key(&error.name) {
            errors.push(error);
        }
    }
    (skills, errors)
}

/// Split `---`-delimited frontmatter off the body. Each delimiter must
/// be a line holding exactly `---` (trailing `\r` tolerated), so a `---`
/// inside a frontmatter value stays data and does not close the block.
fn split_frontmatter(text: &str) -> Result<(&str, &str), String> {
    let mut lines = text.split_inclusive('\n');
    let opened = match lines.next() {
        Some(open) if open.trim_end() == "---" => open.len(),
        _ => return Err("missing frontmatter (start with ---)".to_owned()),
    };
    let mut end = opened;
    for line in lines {
        end += line.len();
        if line.trim_end() == "---" {
            return Ok((&text[opened..end - line.len()], &text[end..]));
        }
    }
    Err("unterminated frontmatter (close with ---)".to_owned())
}

/// Parse an `allowed-tools` value: `[bash, read]` (brackets optional,
/// comma-separated). The dash-per-line YAML form is not supported — the
/// frontmatter parser is line-based.
fn parse_allowed_tools(value: &str) -> Vec<String> {
    value
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|tool| tool.trim().to_owned())
        .filter(|tool| !tool.is_empty())
        .collect()
}

/// Parse one SKILL.md: `---`-delimited frontmatter (name, description,
/// allowed-tools) then the body as instructions; sibling files are
/// resources.
fn parse(name: &str, text: &str, dir: &Path) -> Result<Skill, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (frontmatter, body) = split_frontmatter(text)?;
    let mut description = String::new();
    let mut allowed_tools = Vec::new();
    let mut front_name: Option<String> = None;
    for line in frontmatter.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "name" => front_name = Some(value.to_owned()),
            "description" => value.clone_into(&mut description),
            "allowed-tools" => allowed_tools = parse_allowed_tools(value),
            _ => {}
        }
    }
    let declared = front_name.unwrap_or_else(|| name.to_owned());
    if declared != name {
        return Err(format!(
            "frontmatter name `{declared}` != directory `{name}`"
        ));
    }
    if description.is_empty() {
        return Err("frontmatter missing a description".to_owned());
    }
    let instructions = body.trim().to_owned();
    if instructions.is_empty() {
        return Err("empty instruction body".to_owned());
    }
    let resources = list_resources(dir);
    Ok(Skill {
        name: name.to_owned(),
        dir: dir.to_path_buf(),
        description,
        allowed_tools,
        instructions,
        resources,
    })
}

fn list_resources(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name != "SKILL.md" && entry.path().is_file() {
            out.push(file_name);
        }
    }
    out.sort();
    out
}

/// The system-prompt section listing available skills (token discipline:
/// names + descriptions only; bodies load on invocation). A skill with
/// `allowed-tools` carries the constraint in its line, so the model sees
/// it before invoking.
#[must_use]
pub fn prompt_section(skills: &BTreeMap<String, Skill>) -> String {
    use std::fmt::Write as _;
    if skills.is_empty() {
        return String::new();
    }
    let mut section = String::from("# Available skills\n");
    for skill in skills.values() {
        let _ = write!(
            section,
            "- `skill:{}` — {}{} (invoke the `skill` tool to load)",
            skill.name,
            skill.description,
            allowed_tools_note(&skill.allowed_tools)
        );
    }
    section
}

/// ` (allowed-tools: a, b)` for a non-empty list; empty otherwise.
pub(crate) fn allowed_tools_note(allowed_tools: &[String]) -> String {
    if allowed_tools.is_empty() {
        return String::new();
    }
    format!(" (allowed-tools: {})", allowed_tools.join(", "))
}
