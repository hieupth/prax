//! prax-scenarios — run the ten hard multi-turn coding scenarios
//! against the live stack and write the single-file HTML report.

#![expect(clippy::print_stdout, reason = "this binary prints on purpose")]
#![expect(clippy::print_stderr, reason = "CLI errors go to stderr")]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use prax_scenarios::ScenarioResult;

// A CLI's own stdout is its face; printing is the point.

/// One wall-clock budget for the whole suite. A degraded backend must
/// not let the run outlive the outer harness (which kills silently and
/// would otherwise lose every completed result). The scenario already
/// in flight when the budget trips can still overrun this by at most
/// its own turns × per-turn timeout.
const GLOBAL_BUDGET: Duration = Duration::from_secs(2400);

/// Parse and validate the optional scenario-number argument: `None`
/// runs the whole suite. An unparseable argument, or a number no
/// registered scenario uses, is a CLI error — never a silent
/// full-suite run or a zero-scenario green exit.
fn parse_only(arg: Option<&str>, registered_numbers: &[u8]) -> Result<Option<u8>, String> {
    let Some(raw) = arg else {
        return Ok(None);
    };
    let Ok(n) = raw.parse::<u8>() else {
        return Err(format!(
            "unknown argument `{raw}` — pass a scenario number or nothing \
             for the whole suite"
        ));
    };
    if !registered_numbers.contains(&n) {
        let known = registered_numbers
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "no scenario {n} is registered (registered numbers: {known}) — \
             pass one of those, or nothing for the whole suite"
        ));
    }
    Ok(Some(n))
}

fn report_path(only: Option<u8>) -> PathBuf {
    // A subset run writes a distinct file: it must never clobber the
    // last full-suite report.
    only.map_or_else(
        || PathBuf::from("scenarios-report.html"),
        |n| PathBuf::from(format!("scenarios-report-{n:02}.html")),
    )
}

fn write_report(results: &[ScenarioResult], only: Option<u8>, registered: usize) {
    let scope = only.map_or_else(
        || "all scenarios".to_owned(),
        |n| format!("scenario {n} only"),
    );
    // The full-suite path carries the registered count, so a snapshot
    // written by an interrupt says the run is partial instead of
    // reading as a complete pass over the suite. A subset run compares
    // against nothing.
    let expected = only.is_none().then_some(registered);
    let html = prax_scenarios::html::render(results, "just now", &scope, expected);
    let report = report_path(only);
    std::fs::write(&report, html).expect("write report");
}

fn main() {
    let all = prax_scenarios::scenarios::all();
    let registered = all.len();
    let numbers: Vec<u8> = all.iter().map(|scenario| scenario.number).collect();
    let only = match parse_only(std::env::args().nth(1).as_deref(), &numbers) {
        Ok(only) => only,
        Err(message) => {
            eprintln!("prax-scenarios: {message}");
            std::process::exit(2);
        }
    };
    let base = std::env::var("PRAX_SCENARIOS_DIR")
        .map_or_else(|_| PathBuf::from("/tmp/prax-scenarios"), PathBuf::from);
    let started = Instant::now();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut results = Vec::new();
    for scenario in all {
        if let Some(n) = only
            && scenario.number != n
        {
            continue;
        }
        // The scenario is consumed by run_one; keep the identity for
        // the error row.
        let (number, name, turns) = (scenario.number, scenario.name.clone(), scenario.turns.len());
        eprintln!("== scenario {number:02}: {name}");
        if started.elapsed() > GLOBAL_BUDGET {
            eprintln!("   SKIPPED: global time budget exhausted");
            results.push(ScenarioResult::errored(
                number,
                name,
                turns,
                0,
                "skipped: global time budget exhausted".to_owned(),
            ));
            continue;
        }
        let scenario_started = Instant::now();
        match rt.block_on(prax_scenarios::run::run_one(scenario, &base)) {
            Ok(result) => {
                eprintln!(
                    "   {} ({} turn(s), {}s)",
                    if result.pass { "PASS" } else { "FAIL" },
                    result.turns,
                    result.seconds
                );
                results.push(result);
            }
            // An errored scenario (boot failure, turn timeout, driver
            // error) is a failure, not an absence: record it so the
            // totals and the exit code can never green-light a run
            // with zero evidence.
            Err(error) => {
                eprintln!("   ERROR: {error}");
                results.push(ScenarioResult::errored(
                    number,
                    name,
                    turns,
                    scenario_started.elapsed().as_secs(),
                    error,
                ));
            }
        }
        // Rewrite the report after every scenario: an outer kill then
        // keeps every completed row.
        write_report(&results, only, registered);
    }
    write_report(&results, only, registered);
    let report = report_path(only);
    println!(
        "done: {}/{} pass in {}s — report at {}",
        results.iter().filter(|r| r.pass).count(),
        results.len(),
        started.elapsed().as_secs(),
        report.display()
    );
    if results.iter().any(|r| !r.pass) {
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered() -> Vec<u8> {
        prax_scenarios::scenarios::all()
            .iter()
            .map(|scenario| scenario.number)
            .collect()
    }

    #[test]
    fn no_argument_runs_the_whole_suite() {
        assert_eq!(
            parse_only(None, &registered()),
            Ok(None),
            "an absent argument selects the whole suite"
        );
    }

    #[test]
    fn a_registered_number_selects_that_scenario() {
        let numbers = registered();
        assert_eq!(
            parse_only(Some("1"), &numbers),
            Ok(Some(1)),
            "the first registered number selects its scenario"
        );
        let last = numbers.last().copied().unwrap_or(1);
        assert_eq!(
            parse_only(Some(last.to_string().as_str()), &numbers),
            Ok(Some(last)),
            "the last registered number selects its scenario"
        );
    }

    #[test]
    fn a_typo_is_a_cli_error_not_a_silent_full_suite_run() {
        let error = parse_only(Some("12x"), &registered())
            .expect_err("an unparseable argument must be refused");
        assert!(
            error.contains("12x"),
            "the error names the bad argument: {error}"
        );
    }

    #[test]
    fn an_unregistered_number_is_a_cli_error_not_a_zero_scenario_green() {
        let error = parse_only(Some("99"), &registered())
            .expect_err("a number no scenario uses must be refused");
        assert!(
            error.contains("99"),
            "the error names the unknown number: {error}"
        );
    }
}
