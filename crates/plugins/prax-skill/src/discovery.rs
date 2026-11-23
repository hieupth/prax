//! Skill discovery: `.prax/skills/*/SKILL.md`, frontmatter first.

use std::collections::BTreeMap;
use std::path::Path;

/// One discovered skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Directory name (the invocation id).
    pub name: String,
    /// Frontmatter description.
    pub description: String,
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

/// Parse one SKILL.md: `---`-delimited frontmatter (name, description)
/// then the body as instructions; sibling files are resources.
fn parse(name: &str, text: &str, dir: &Path) -> Result<Skill, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (frontmatter, body) = split_frontmatter(text)?;
    let mut description = String::new();
    let mut front_name: Option<String> = None;
    for line in frontmatter.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "name" => front_name = Some(value.to_owned()),
            "description" => value.clone_into(&mut description),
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
        description,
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
/// names + descriptions only; bodies load on invocation).
#[must_use]
pub fn prompt_section(skills: &BTreeMap<String, Skill>) -> String {
    use std::fmt::Write as _;
    if skills.is_empty() {
        return String::new();
    }
    let mut section = String::from("# Available skills\n");
    for skill in skills.values() {
        let _ = writeln!(
            section,
            "- `skill:{}` — {} (invoke the `skill` tool to load)",
            skill.name, skill.description
        );
    }
    section
}
