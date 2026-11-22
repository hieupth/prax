//! The single-file HTML report: CSS inline, transcripts inline, no
//! external references.

use crate::ScenarioResult;

/// Render the report. Everything inline by construction. `scope`
/// states what the run covered ("all scenarios", "scenario 3 only")
/// so a subset run can never read as a complete one.
#[must_use]
pub fn render(results: &[ScenarioResult], started_at: &str, scope: &str) -> String {
    let mut rows = String::new();
    for r in results {
        let status = if r.pass { "PASS" } else { "FAIL" };
        let mut failures = String::new();
        if !r.failures.is_empty() {
            failures.push_str("<ul>");
            for f in &r.failures {
                let item = format!("<li>{}</li>", html_escape(f));
                failures.push_str(&item);
            }
            failures.push_str("</ul>");
        }
        let row = format!(
            "<tr class=\"{cls}\"><td>{no}</td><td>{name}</td><td>{status}</td>\
             <td>{turns}</td><td>{secs}s</td><td>{failures}</td></tr>",
            cls = if r.pass { "pass" } else { "fail" },
            no = r.number,
            name = html_escape(&r.name),
            status = status,
            turns = r.turns,
            secs = r.seconds,
            failures = failures,
        );
        rows.push_str(&row);
    }

    let mut details = String::new();
    for r in results {
        let block = format!(
            "<h2>#{no:02} {name} — {status}</h2><p>{turns} turn(s), {secs}s</p>\
             <pre>{final}</pre>",
            no = r.number,
            name = html_escape(&r.name),
            status = if r.pass { "PASS" } else { "FAIL" },
            turns = r.turns,
            secs = r.seconds,
            final = html_escape(&r.final_text),
        );
        details.push_str(&block);
    }

    let passed = results.iter().filter(|r| r.pass).count();
    let failed = results.len() - passed;
    format!(
        "<!doctype html>\
<html lang=\"vi\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>prax scenarios report</title>\
<style>\
:root {{ color-scheme: dark; }}\
body {{ margin:0; font:14px/1.5 -apple-system,'Segoe UI',Roboto,sans-serif; background:#0f1117; color:#d6d9e0; padding:24px; }}\
h1 {{ font-size:20px; margin:0 0 4px; color:#f3f5f9; }}\
.meta {{ color:#8b93a7; font-size:12px; margin-bottom:20px; }}\
table {{ border-collapse:collapse; width:100%; margin-bottom:24px; }}\
th,td {{ border:1px solid #232937; padding:8px 12px; text-align:left; font-size:13px; }}\
th {{ background:#161a23; color:#9fb3e8; }}\
tr.pass td:nth-child(3) {{ color:#7ee787; font-weight:600; }}\
tr.fail td:nth-child(3) {{ color:#ff7b72; font-weight:600; }}\
h2 {{ font-size:15px; color:#9fb3e8; margin:24px 0 8px; }}\
pre {{ background:#161a23; border:1px solid #232937; border-radius:8px; padding:12px; overflow-x:auto; font:12px/1.45 ui-monospace,monospace; color:#c8d0dd; white-space:pre-wrap; }}\
ul {{ margin:4px 0; padding-left:18px; }}\
</style></head><body>\
<h1>prax scenarios — {passed} pass / {failed} fail / {total} scenarios</h1>\
<div class=\"meta\">generated {when} · {scope} · single-file static report</div>\
<table><tr><th>#</th><th>scenario</th><th>status</th><th>turns</th><th>time</th><th>failures</th></tr>{rows}</table>\
{details}\
</body></html>",
        passed = passed,
        failed = failed,
        total = results.len(),
        when = started_at,
        scope = scope,
        rows = rows,
        details = details,
    )
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errored_scenarios_render_as_fail_and_count_in_the_totals() {
        let pass = ScenarioResult {
            number: 1,
            name: String::from("a"),
            pass: true,
            turns: 1,
            seconds: 1,
            final_text: String::from("ok"),
            failures: Vec::new(),
        };
        let errored = ScenarioResult::errored(
            2,
            String::from("b"),
            1,
            5,
            String::from("turn 1 failed: boom"),
        );
        let html = render(&[pass, errored], "just now", "all scenarios");
        assert!(
            html.contains("1 pass / 1 fail / 2 scenarios"),
            "totals must count errored rows: {html}"
        );
        assert_eq!(
            html.matches("<td>FAIL</td>").count(),
            1,
            "the errored scenario must render as FAIL"
        );
        assert!(
            html.contains("turn 1 failed: boom"),
            "the error text must reach the report"
        );
        assert!(
            html.contains("all scenarios"),
            "the scope must appear in the report meta: {html}"
        );
    }
}
