//! prax-scenarios — run the ten hard multi-turn coding scenarios
//! against the live stack and write the single-file HTML report.

#![expect(clippy::print_stdout, reason = "this binary prints on purpose")]
#![expect(clippy::print_stderr, reason = "CLI errors go to stderr")]

use std::path::PathBuf;

// A CLI's own stdout is its face; printing is the point.

fn main() {
    let only: Option<u8> = std::env::args().nth(1).and_then(|a| a.parse().ok());
    let base = std::env::var("PRAX_SCENARIOS_DIR")
        .map_or_else(|_| PathBuf::from("/tmp/prax-scenarios"), PathBuf::from);
    let started = std::time::Instant::now();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut results = Vec::new();
    for scenario in prax_scenarios::scenarios::all() {
        if let Some(n) = only
            && scenario.number != n
        {
            continue;
        }
        eprintln!("== scenario {:02}: {}", scenario.number, scenario.name);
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
            Err(error) => {
                eprintln!("   ERROR: {error}");
            }
        }
    }
    let html = prax_scenarios::html::render(&results, "just now");
    let report = PathBuf::from("scenarios-report.html");
    std::fs::write(&report, html).expect("write report");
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
