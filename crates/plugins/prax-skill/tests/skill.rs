//! Skill behavior: discovery (workspace + user layers), skipping,
//! prompt discipline, progressive loading.

use std::path::{Path, PathBuf};

use prax_skill::SkillCatalog;
use prax_skill::discovery::{Skill, discover, discover_layered, prompt_section};

fn workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-skill-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".prax").join("skills")).expect("creates tree");
    dir
}

/// A hermetic stand-in for `$HOME` (user-level skills layer).
fn user_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("prax-skill-home-{tag}-{}", std::process::id()));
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
            dir: root.join(".prax/skills/deploy"),
            description: "Ship the app".to_owned(),
            allowed_tools: Vec::new(),
            instructions: "1. run tests\n2. tag\n3. push".to_owned(),
            resources: vec!["runbook.md".to_owned()],
        }
    );
}

#[test]
fn allowed_tools_are_parsed_and_surfaced_to_the_model() {
    let root = workspace("allowed");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\nallowed-tools: [bash, read]\n",
        "1. tests",
    );
    write_skill(
        &root,
        "free",
        "name: free\ndescription: No limits\n",
        "body",
    );

    let (skills, errors) = discover(&root);
    assert!(
        errors.is_empty(),
        "allowed-tools parses cleanly: {errors:?}"
    );
    assert_eq!(
        skills.get("deploy").expect("found").allowed_tools,
        vec!["bash".to_owned(), "read".to_owned()],
        "the bracket list parses into tool names"
    );
    assert!(
        skills.get("free").expect("found").allowed_tools.is_empty(),
        "no allowed-tools means unrestricted (empty list)"
    );

    let catalog = SkillCatalog::with_roots(root, None);
    let summaries = catalog.summaries();
    let deploy = summaries
        .iter()
        .find(|s| s.name == "deploy")
        .expect("found");
    assert!(
        deploy.description.contains("(allowed-tools: bash, read)"),
        "the constraint rides the summary so the model sees it: {}",
        deploy.description
    );
    let free = summaries.iter().find(|s| s.name == "free").expect("found");
    assert_eq!(
        free.description, "No limits",
        "an unrestricted skill keeps its raw description"
    );
    assert!(
        prompt_section(&skills).contains("(allowed-tools: bash, read)"),
        "the prompt section carries the constraint too"
    );
}

#[test]
fn a_user_level_skill_loads_beside_a_workspace_skill() {
    let root = workspace("user-layer");
    let home = user_home("user-layer");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "body",
    );
    write_skill(
        &home,
        "notes",
        "name: notes\ndescription: Take notes\n",
        "1. write",
    );
    std::fs::write(home.join(".prax/skills/notes/template.md"), "template").expect("writes");

    let (skills, errors) = discover_layered(&root, Some(&home));
    assert!(errors.is_empty(), "both layers scan cleanly: {errors:?}");
    assert_eq!(
        skills.keys().collect::<Vec<_>>(),
        vec!["deploy", "notes"],
        "the user skill sits beside the workspace skill"
    );

    // The catalogue sees both layers, and a user skill's resources load
    // from the USER directory.
    let catalog = SkillCatalog::with_roots(root, Some(home));
    let names = catalog
        .summaries()
        .into_iter()
        .map(|summary| summary.name)
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        vec!["deploy", "notes"],
        "the catalogue merges layers"
    );
    let notes = catalog
        .load_resources("notes", &["template.md".to_owned()])
        .expect("loads");
    assert_eq!(
        notes.resources.get("template.md").map(String::as_str),
        Some("template"),
        "user-layer resources resolve against the user directory"
    );
}

#[test]
fn a_workspace_skill_shadows_a_same_named_user_skill() {
    let root = workspace("shadow");
    let home = user_home("shadow");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: WORKSPACE VERSION\n",
        "body",
    );
    write_skill(
        &home,
        "deploy",
        "name: deploy\ndescription: user version\n",
        "body",
    );
    // A broken user skill sharing a workspace name is shadowed entirely;
    // a broken one with its own name still reports.
    write_skill(&home, "deploy2", "name: other\ndescription: x\n", "body");

    let (skills, errors) = discover_layered(&root, Some(&home));
    assert_eq!(
        skills.get("deploy").expect("found").description,
        "WORKSPACE VERSION",
        "the workspace definition wins the clash"
    );
    assert_eq!(
        skills.len(),
        1,
        "the user layer adds nothing else: {skills:?}"
    );
    assert_eq!(
        errors.len(),
        1,
        "the shadowed skill's skip reason is dropped: {errors:?}"
    );
    assert!(
        errors[0].reason.contains("!="),
        "only the unshadowed user skill reports: {errors:?}"
    );

    let catalog = SkillCatalog::with_roots(root, Some(home));
    assert_eq!(
        catalog.summaries()[0].description,
        "WORKSPACE VERSION",
        "the catalogue resolves the clash the same way"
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
fn skill_invocation_lists_resources_then_loads_them_on_request() {
    let root = workspace("tool");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "1. tests\n2. push",
    );
    std::fs::write(root.join(".prax/skills/deploy/runbook.md"), "the runbook").expect("writes");

    let catalog = SkillCatalog::with_roots(root, None);
    // Invocation: instructions plus the LISTING — no bodies.
    let loaded = catalog.load("deploy").expect("loads");
    assert!(loaded.instructions.contains("1. tests"));
    assert!(
        loaded.resources.is_empty(),
        "the invocation does not read resource bodies: {:?}",
        loaded.resources
    );
    assert_eq!(
        loaded.listing,
        vec![prax_skill::ResourceListing {
            name: "runbook.md".to_owned(),
            size: u64::try_from("the runbook".len()).expect("file size fits u64"),
        }],
        "the listing carries name + size"
    );

    // Follow-up: requested bodies load.
    let follow_up = catalog
        .load_resources("deploy", &["runbook.md".to_owned()])
        .expect("loads");
    assert_eq!(
        follow_up.resources.get("runbook.md").map(String::as_str),
        Some("the runbook"),
        "the requested body loads on the follow-up call"
    );

    assert!(catalog.load("ghost").is_none(), "unknown skills still fail");
}

#[test]
fn a_requested_resource_outside_the_catalogue_reports_why() {
    let root = workspace("unknown-resource");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "1. tests",
    );
    std::fs::write(root.join(".prax/skills/deploy/runbook.md"), "the runbook").expect("writes");

    let catalog = SkillCatalog::with_roots(root, None);
    let follow_up = catalog
        .load_resources("deploy", &["secret.md".to_owned(), "runbook.md".to_owned()])
        .expect("loads");
    let reason = follow_up
        .unavailable
        .get("secret.md")
        .expect("an uncatalogued request is reported, never silently dropped");
    assert!(
        reason.contains("not listed") && reason.contains("runbook.md"),
        "the reason names the mistake and the available resources: {reason}"
    );
    assert_eq!(
        follow_up.resources.get("runbook.md").map(String::as_str),
        Some("the runbook"),
        "the valid part of the request still loads"
    );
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
    let catalog = SkillCatalog::with_roots(root, None);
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
fn the_listing_marks_a_vanished_resource_unavailable() {
    let root = workspace("listing-unavailable");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "1. tests",
    );
    std::fs::write(root.join(".prax/skills/deploy/runbook.md"), "the runbook").expect("writes");

    let catalog = SkillCatalog::with_roots(root.clone(), None);
    // The catalogue scanned the resource; the file vanishes before the
    // listing (deleted, unreadable, or raced). The listing must say so.
    std::fs::remove_file(root.join(".prax/skills/deploy/runbook.md")).expect("removes");

    let loaded = catalog
        .load("deploy")
        .expect("the skill itself still loads");
    assert!(
        loaded.listing.is_empty(),
        "the gone file is not listed as loadable: {:?}",
        loaded.listing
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

#[test]
fn a_vanished_resource_requested_by_name_reports_unavailable() {
    let root = workspace("request-unavailable");
    write_skill(
        &root,
        "deploy",
        "name: deploy\ndescription: Ship it\n",
        "1. tests",
    );
    std::fs::write(root.join(".prax/skills/deploy/runbook.md"), "the runbook").expect("writes");

    let catalog = SkillCatalog::with_roots(root.clone(), None);
    std::fs::remove_file(root.join(".prax/skills/deploy/runbook.md")).expect("removes");

    let follow_up = catalog
        .load_resources("deploy", &["runbook.md".to_owned()])
        .expect("the skill itself still loads");
    let reason = follow_up
        .unavailable
        .get("runbook.md")
        .expect("a requested-but-unreadable resource is reported, never silently dropped");
    assert!(
        reason.starts_with("unreadable"),
        "the reason tells the model why: {reason}"
    );
    assert!(
        follow_up.resources.is_empty(),
        "nothing pretends to be loaded: {:?}",
        follow_up.resources
    );
}

#[test]
fn a_mid_session_rescan_picks_up_new_skills() {
    let root = workspace("rescan");
    let catalog = SkillCatalog::with_roots(root.clone(), None);
    assert!(
        catalog.summaries().is_empty(),
        "an empty workspace starts empty"
    );

    // Wave A wired rescan-per-step: a skill written between steps must
    // reach the next one.
    write_skill(
        &root,
        "late",
        "name: late\ndescription: Arrived mid-session\n",
        "body",
    );
    catalog.rescan();
    let names = catalog
        .summaries()
        .into_iter()
        .map(|summary| summary.name)
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["late"], "the rescan sees the new skill");
}
