//! The runner: fresh workspace per scenario, real LLM turns, code
//! assertions, HTML report.

use std::path::Path;
use std::time::Instant;

use prax_contract::session::AgentRegistrySlot;
use prax_contract::turn::TurnDriverSlot;

use crate::ScenarioResult;

/// How long one turn may take before the scenario gives up.
const TURN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// What one scenario defines: fixture + turns + asserts.
#[expect(
    missing_debug_implementations,
    reason = "carries fn pointers by design; Debug would print nothing useful"
)]
pub struct Scenario {
    /// The number for the report.
    pub number: u8,
    /// The short name.
    pub name: String,
    /// Creates the fixture files inside the fresh workspace.
    pub fixture: fn(&Path),
    /// The user messages, in order.
    pub turns: Vec<String>,
    /// Asserts observable outcomes inside the workspace; receives the
    /// final assistant text the turns produced (for answer-level
    /// assertions). Returns failure messages (empty = pass).
    pub assert: fn(&Path, &str) -> Vec<String>,
}

/// Run one scenario end to end against the live stack.
///
/// # Errors
///
/// Boot or driver failures (the scenario ran at all).
pub async fn run_one(scenario: Scenario, base: &Path) -> Result<ScenarioResult, String> {
    let dir = base.join(format!("{:02}-{}", scenario.number, slug(&scenario.name)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    (scenario.fixture)(&dir);

    let started = Instant::now();
    let stack = prax::boot_stack(&prax::StackConfig {
        gateway: false,
        permissive: true,
        // No step selector: the heuristic keyword-scorer can drop the
        // execution tool when the user's vocabulary (git/commit/merge)
        // does not appear in the tool's description — scenario 7/10
        // starved exactly this way before this line existed.
        selector: false,
        workspace: dir.clone(),
        data_dir: dir.join(".data"),
        port: 0,
        token: None,
    })
    .await?;

    let agents = stack
        .ctx
        .try_service::<AgentRegistrySlot>()
        .map_err(|e| format!("registry: {e}"))?;
    let driver = stack
        .ctx
        .try_service::<TurnDriverSlot>()
        .map_err(|e| format!("driver: {e}"))?;
    let agent = agents
        .registry
        .create(
            prax_contract::auth::PrincipalId("operator".to_owned()),
            prax_contract::session::now_millis(),
        )
        .map_err(|e| e.to_string())?;

    let mut final_text = String::new();
    for (index, message) in scenario.turns.iter().enumerate() {
        let report = tokio::time::timeout(
            TURN_TIMEOUT,
            driver.driver.run_turn(
                prax_contract::session::AgentId(agent.id.0),
                &agent.session,
                message,
            ),
        )
        .await
        .map_err(|_| format!("turn {} did not settle within {TURN_TIMEOUT:?}", index + 1))?
        .map_err(|e| format!("turn {} failed: {e:?}", index + 1))?;
        final_text = report.final_text;
    }
    stack.host.shutdown().await.map_err(|e| e.to_string())?;

    let failures = (scenario.assert)(&dir, &final_text);
    Ok(ScenarioResult {
        number: scenario.number,
        name: scenario.name,
        pass: failures.is_empty(),
        turns: scenario.turns.len(),
        seconds: started.elapsed().as_secs(),
        final_text: final_text.chars().take(2000).collect(),
        failures,
    })
}

fn slug(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}
