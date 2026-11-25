//! Skill behavior: discovery, skipping, prompt discipline, loading.

use std::path::{Path, PathBuf};

use prax_skill::SkillCatalog;
use prax_skill::discovery::{Skill, discover, prompt_section};

fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-skill-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".prax").join("skills")).expect("creates tree");
    dir
}

fn write_skill(root: &Path, name: &str, frontmatter: &str, body: &str) {
    let dir = root.join(".prax").join("skills").join(name);
    std::fs::create_dir_all(&dir).expect("creates skill dir");
    std::fs::write(
        dir.join("SKILL.md"),
        format!("---\n{frontmatter}---\n\n{body}"),
    )
    .expect("writes");
}

#[test]
fn discovery_finds_skills_and_their_resources() {
    let root = workspace("find");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship the app\n",
        "1. run tests\n2. tag\n3. push\n",
    );
    std::fs::write(
        root.join(".prax/skills/deploy/runbook.md"),
        "# runbook\ndetails",
    )
    .expect("writes resource");

    let (skills, errors) = discover(&root);
    assert_eq!(errors.len(), 0, "no broken skills: {errors:?}");
    let deploy = skills.get("deploy").expect("found");
    assert_eq!(
        deploy,
        &Skill {
            name: "deploy".to_owned(),
            description: "Ship the app".to_owned(),
            instructions: "1. run tests\n2. tag\n3. push".to_owned(),
            resources: vec!["runbook.md".to_owned()],
        }
    );
}

#[test]
fn a_frontmatter_value_may_contain_a_dash_run() {
    let root = workspace("dash-value");
    let dir = root.join(".prax").join("skills").join("tricky");
    std::fs::create_dir_all(&dir).expect("creates skill dir");
    // `---` inside a frontmatter VALUE is data, not a delimiter: the
    // frontmatter runs to the line that is exactly `---`.
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: tricky\ndescription: uses --- separators in prose\n---\nBody.\n",
    )
    .expect("writes");

    let (skills, errors) = discover(&root);
    assert!(
        errors.is_empty(),
        "a `---` inside a value must not corrupt the skill: {errors:?}"
    );
    let skill = skills.get("tricky").expect("the skill is found");
    assert_eq!(
        skill.description, "uses --- separators in prose",
        "the full value survives"
    );
    assert_eq!(
        skill.instructions, "Body.",
        "the body starts after the delimiter"
    );
}

#[test]
fn delimiters_must_be_lines_of_their_own() {
    let root = workspace("delimiter-lines");
    let dir = root.join(".prax").join("skills").join("tight");
    std::fs::create_dir_all(&dir).expect("creates skill dir");
    // `---name: tight` is not an opening delimiter, so the file has no
    // frontmatter at all and the skill is skipped with that reason.
    std::fs::write(
        dir.join("SKILL.md"),
        "---name: tight\ndescription: x\n---\nBody.\n",
    )
    .expect("writes");

    let (skills, errors) = discover(&root);
    assert!(
        skills.is_empty(),
        "a file without real frontmatter is not a skill: {skills:?}"
    );
    assert_eq!(errors.len(), 1, "exactly one skipped entry: {errors:?}");
    let reason = errors
        .first()
        .map(|error| error.reason.clone())
        .unwrap_or_default();
    assert!(
        reason.contains("missing frontmatter"),
        "the reason names the missing delimiter: {reason:?}"
    );
}

#[test]
fn broken_skills_are_skipped_with_reasons_not_fatal() {
    let root = workspace("broken");
    write_skill(&root, "good", "name: good\ndescription: works\n", "body");
    // name mismatch
    write_skill(&root, "renamed", "name: other\ndescription: x\n", "body");
    // missing description
    write_skill(&root, "nodesc", "name: nodesc\n", "body");
    // no SKILL.md at all
    std::fs::create_dir_all(root.join(".prax/skills/empty")).expect("creates");

    let (skills, errors) = discover(&root);
    assert_eq!(skills.len(), 1, "the good one survives: {skills:?}");
    assert_eq!(errors.len(), 3, "each broken one reports: {errors:?}");
    let reasons: Vec<String> = errors.iter().map(|error| error.reason.clone()).collect();
    assert!(reasons.iter().any(|reason| reason.contains("!=")));
    assert!(reasons.iter().any(|reason| reason.contains("description")));
    assert!(reasons.iter().any(|reason| reason.contains("no SKILL.md")));
}

#[test]
fn prompt_section_lists_names_and_descriptions_only() {
    let root = workspace("prompt");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "SECRET INSTRUCTIONS BODY",
    );
    let (skills, _) = discover(&root);
    let section = prompt_section(&skills);
    assert!(section.contains("`skill:deploy`"));
    assert!(section.contains("Ship it"));
    assert!(
        !section.contains("SECRET INSTRUCTIONS"),
        "bodies never bloat the prompt"
    );
}

#[test]
fn no_skills_is_a_valid_silent_state() {
    let root = workspace("empty");
    let (skills, errors) = discover(&root);
    assert!(skills.is_empty());
    assert_eq!(errors.len(), 0, "no broken skills");
    assert_eq!(prompt_section(&skills), "");
}

#[test]
fn skill_tool_loads_full_instructions_and_resources() {
    let root = workspace("tool");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "1. tests\n2. push",
    );
    std::fs::write(root.join(".prax/skills/deploy/runbook.md"), "the runbook").expect("writes");

    let catalog = SkillCatalog::new(root);
    let loaded = catalog.load("deploy").expect("loads");
    let body = format!(
        "# skill: {} — {}\n\n{}",
        loaded.name, loaded.description, loaded.instructions
    );
    assert!(body.contains("1. tests"));
    assert_eq!(
        loaded.resources.get("runbook.md").map(String::as_str),
        Some("the runbook")
    );
    assert!(catalog.load("ghost").is_none());
}

#[test]
fn a_loaded_skill_reaches_the_catalogue_summary() {
    let root = workspace("summary");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship the service safely\n",
        "SECRET INSTRUCTIONS BODY",
    );
    let catalog = SkillCatalog::new(root);
    assert_eq!(
        catalog.summaries(),
        vec![prax_contract::prompt::SkillSummary {
            name: "deploy".to_owned(),
            description: "Ship the service safely".to_owned(),
        }],
        "the summary carries name + description only — bodies never ride it"
    );
}

#[test]
fn an_unreadable_resource_is_reported_not_silently_dropped() {
    let root = workspace("unavailable");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "1. tests",
    );
    std::fs::write(root.join(".prax/skills/deploy/runbook.md"), "the runbook").expect("writes");

    let catalog = SkillCatalog::new(root.clone());
    // The catalogue scanned the resource; the file vanishes before load
    // (deleted, unreadable, or raced). The load must say so.
    std::fs::remove_file(root.join(".prax/skills/deploy/runbook.md")).expect("removes");

    let loaded = catalog
        .load("deploy")
        .expect("the skill itself still loads");
    assert!(
        !loaded.resources.contains_key("runbook.md"),
        "the gone file is not in the readable set: {:?}",
        loaded.resources
    );
    let reason = loaded
        .unavailable
        .get("runbook.md")
        .expect("a catalogued-but-unreadable resource is reported, never silently dropped");
    assert!(
        reason.starts_with("unreadable"),
        "the reason tells the model why: {reason}"
    );
}
