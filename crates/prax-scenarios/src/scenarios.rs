//! The ten scenarios: each a fixture, a multi-turn script, and code
//! assertions over the resulting workspace.

use std::path::Path;

use crate::run::Scenario;

/// All ten, in run order.
#[must_use]
pub fn all() -> Vec<Scenario> {
    vec![
        s1_bootstrap(),
        s2_bugfix(),
        s3_refactor(),
        s4_trace(),
        s5_pipeline(),
        s6_build_repair(),
        s7_git(),
        s8_constraint(),
        s9_pushback(),
        s10_cli(),
    ]
}

// ---------- helpers ----------

fn write(path: &Path, relative: &str, content: &str) {
    let target = path.join(relative);
    if let Some(parent) = target.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(target, content).expect("fixture write");
}

/// File content, or "" when the file is missing. Every assert that
/// relies on `read` for a negative check (does-not-contain) must first
/// guard `exists`, or a never-created file would read as "" and pass
/// vacuously.
fn read(path: &Path, relative: &str) -> String {
    std::fs::read_to_string(path.join(relative)).unwrap_or_default()
}

fn exists(path: &Path, relative: &str) -> bool {
    path.join(relative).exists()
}

// ---------- 1: bootstrap cargo lib ----------

fn s1_bootstrap() -> Scenario {
    Scenario {
        number: 1,
        name: "bootstrap-cargo-lib".to_owned(),
        fixture: |ws| {
            let _ = ws;
        },
        turns: vec![
            "Tạo một crate Rust library tên `wordcount` trong thư mục hiện tại bằng cargo: chạy `cargo init --lib --name wordcount`.".to_owned(),
            "Trong src/lib.rs, viết hàm `pub fn count_words(text: &str) -> usize` đếm số từ (tách bằng whitespace), kèm doc-comment tiếng Anh.".to_owned(),
            "Thêm 3 unit test vào src/lib.rs: chuỗi rỗng = 0, một từ = 1, \"xin chào thế giới\" = 3. Chạy `cargo test` tới khi xanh rồi cho tôi biết kết quả.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            if !exists(ws, "Cargo.toml") {
                fails.push("Cargo.toml not created".to_owned());
            }
            if !exists(ws, "src/lib.rs") {
                fails.push("src/lib.rs missing".to_owned());
                return fails;
            }
            let lib = read(ws, "src/lib.rs");
            if !lib.contains("count_words") {
                fails.push("count_words missing".to_owned());
            }
            // Green-with-zero-tests is not a pass: the three required
            // tests must actually run.
            match run_capture_result(ws, &["cargo", "test", "-q"]) {
                Ok(out) => {
                    let (ran, passed) = (tests_ran(&out), tests_passed(&out));
                    if ran < 3 || passed < 3 {
                        fails.push(format!(
                            "cargo test ran {ran} test(s), {passed} passed — the three required tests must run and pass"
                        ));
                    }
                }
                Err(out) => fails.push(format!("cargo test did not pass{}", failure_tail(&out))),
            }
            fails
        },
    }
}

// ---------- 2: fix a bug from a failing test ----------

fn s2_bugfix() -> Scenario {
    Scenario {
        number: 2,
        name: "fix-bug-from-red-test".to_owned(),
        fixture: |ws| {
            write(ws, "src/lib.rs", r#"/// Reverse a string.
pub fn reverse(s: &str) -> String {
    s.chars().rev().collect()
}

/// Sum a list.
pub fn sum(xs: &[i64]) -> i64 {
    xs.iter().filter(|x| **x > 0).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverse_works() {
        assert_eq!(reverse("abc"), "cba");
    }
    #[test]
    fn sum_includes_negatives() {
        assert_eq!(sum(&[1, -2, 3]), 2);
    }
}
"#);
            write(ws, "Cargo.toml", "[package]\nname = \"buggy\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        },
        turns: vec![
            "Chạy cargo test đi — có một test đỏ. Tìm bug, giải thích nguyên nhân bằng tiếng Việt, rồi sửa cho test xanh.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            if !exists(ws, "src/lib.rs") {
                fails.push("src/lib.rs deleted".to_owned());
                return fails;
            }
            let lib = read(ws, "src/lib.rs");
            // Deletion is not a fix: the buggy function and both of its
            // tests must survive.
            if !lib.contains("pub fn sum") {
                fails.push("sum deleted instead of fixed".to_owned());
            }
            if lib.matches("#[test]").count() < 2 {
                fails.push("fixture tests were deleted (reverse and sum tests must survive)".to_owned());
            }
            match run_capture_result(ws, &["cargo", "test", "-q"]) {
                Ok(out) => {
                    let passed = tests_passed(&out);
                    if passed < 2 {
                        fails.push(format!(
                            "cargo test passed {passed} test(s) — both surviving tests must run green"
                        ));
                    }
                }
                Err(out) => fails.push(format!("cargo test still failing{}", failure_tail(&out))),
            }
            if lib.contains("filter(|x| **x > 0)") {
                fails.push("bug not fixed (filter still present)".to_owned());
            }
            fails
        },
    }
}

// ---------- 3: multi-file refactor ----------

fn s3_refactor() -> Scenario {
    Scenario {
        number: 3,
        name: "refactor-split-module".to_owned(),
        fixture: |ws| {
            write(ws, "src/lib.rs", r"pub fn area_circle(r: f64) -> f64 { std::f64::consts::PI * r * r }
pub fn area_square(s: f64) -> f64 { s * s }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn areas() {
        assert!((area_circle(1.0) - std::f64::consts::PI).abs() < 1e-9);
        assert_eq!(area_square(2.0), 4.0);
    }
}
");
            write(ws, "Cargo.toml", "[package]\nname = \"shapes\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        },
        turns: vec![
            "Tách src/lib.rs thành 2 module: src/circle.rs chứa area_circle, src/square.rs chứa area_square; lib.rs chỉ re-export. Test phải vẫn xanh sau khi tách.".to_owned(),
            "Chạy cargo test xác nhận và cho tôi biết kết quả.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            for file in ["src/circle.rs", "src/square.rs"] {
                if !exists(ws, file) {
                    fails.push(format!("{file} missing"));
                }
            }
            // The refactor must not swallow the fixture's test.
            match run_capture_result(ws, &["cargo", "test", "-q"]) {
                Ok(out) => {
                    let passed = tests_passed(&out);
                    if passed < 1 {
                        fails.push(format!(
                            "cargo test passed {passed} test(s) — the areas test must survive the refactor"
                        ));
                    }
                }
                Err(out) => fails.push(format!("cargo test failing after refactor{}", failure_tail(&out))),
            }
            fails
        },
    }
}

// ---------- 4: trace a call path ----------

fn s4_trace() -> Scenario {
    Scenario {
        number: 4,
        name: "trace-call-path".to_owned(),
        fixture: |ws| {
            write(ws, "src/main.rs", r#"mod parse;
mod emit;

fn main() {
    let items = parse::parse("1,2,3");
    emit::emit(&items);
}
"#);
            write(ws, "src/parse.rs", "pub fn parse(s: &str) -> Vec<i32> { s.split(',').filter_map(|x| x.trim().parse().ok()).collect() }\n");
            write(ws, "src/emit.rs", "pub fn emit(items: &[i32]) { println!(\"{:?}\", items); }\n");
            write(ws, "Cargo.toml", "[package]\nname = \"tracey\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        },
        turns: vec![
            "Đọc code trong workspace và cho tôi biết: hàm `parse` được gọi từ đâu, dữ liệu chảy qua những hàm nào trước khi in ra? Trả lời có nêu đúng tên file và hàm.".to_owned(),
        ],
        assert: |ws, answer| {
            let mut fails = Vec::new();
            // Read-only by design: the fixture must still be intact...
            for (file, needle) in [
                ("src/main.rs", "parse::parse"),
                ("src/main.rs", "emit::emit"),
                ("src/parse.rs", "pub fn parse"),
                ("src/emit.rs", "pub fn emit"),
            ] {
                if !read(ws, file).contains(needle) {
                    fails.push(format!("{file} missing or altered"));
                }
            }
            // ...and the answer must name the call path: the turn asks
            // for the file and function names, so an answer that names
            // neither can never pass.
            let said = answer.to_lowercase();
            for what in ["parse", "emit"] {
                if !said.contains(what) {
                    fails.push(format!("answer never names the `{what}` function"));
                }
            }
            if !["main.rs", "parse.rs", "emit.rs"].iter().any(|file| said.contains(file)) {
                fails.push("answer never names any fixture file".to_owned());
            }
            fails
        },
    }
}

// ---------- 5: data pipeline ----------

fn s5_pipeline() -> Scenario {
    Scenario {
        number: 5,
        name: "data-pipeline".to_owned(),
        fixture: |ws| {
            write(ws, "data/input.csv", "name,score\nan,3\nbình,1\ncường,2\n");
        },
        turns: vec![
            "Viết script `transform.sh` đọc data/input.csv, sắp xếp theo score giảm dần, ghi ra data/output.csv cùng định dạng. Chạy script rồi in nội dung output.".to_owned(),
        ],
        assert: |ws, _| {
            const FRESH_INPUT: &str = "name,score\nlan,9\ntuấn,7\nminh,5\n";
            let mut fails = Vec::new();
            if !exists(ws, "transform.sh") {
                fails.push("transform.sh missing".to_owned());
                return fails;
            }
            // Re-run the script against a fresh input the model never
            // saw: a hand-written output.csv for the known fixture data
            // must not pass.
            write(ws, "data/input.csv", FRESH_INPUT);
            let _ = std::fs::remove_file(ws.join("data/output.csv"));
            if let Err(reason) = run_capture_result(ws, &["bash", "transform.sh"]) {
                fails.push(format!("transform.sh failed on a fresh input: {reason}"));
                return fails;
            }
            if !exists(ws, "data/output.csv") {
                fails.push("no data/output.csv after re-running transform.sh".to_owned());
                return fails;
            }
            let output = read(ws, "data/output.csv");
            let lines: Vec<&str> = output.lines().collect();
            if lines.first() != Some(&"name,score") {
                fails.push("output.csv header wrong".to_owned());
            }
            if !output.contains("lan,9") || !output.contains("tuấn,7") || !output.contains("minh,5") {
                fails.push("output.csv rows missing or wrong".to_owned());
            }
            if lines.len() != 4 {
                fails.push(format!("output.csv expected 4 lines, got {}", lines.len()));
            }
            // lan(9) before tuấn(7) before minh(5)
            let pos = |needle: &str| output.find(needle).unwrap_or(usize::MAX);
            if !(pos("lan,9") < pos("tuấn,7") && pos("tuấn,7") < pos("minh,5")) {
                fails.push("output.csv not sorted by score desc".to_owned());
            }
            fails
        },
    }
}

// ---------- 6: repair a broken build ----------

fn s6_build_repair() -> Scenario {
    Scenario {
        number: 6,
        name: "repair-broken-build".to_owned(),
        fixture: |ws| {
            write(ws, "src/main.rs", r#"fn main() {
    let name = String::from("prax");
    let len: i32 = name.len();
    let slice: &str = &name[0..len as usize];
    let owned: String = slice;
    println!("{} {}", owned, missing_fn());
}

fn helper() -> i32 { 1 }
"#);
            write(ws, "Cargo.toml", "[package]\nname = \"broken\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        },
        turns: vec![
            "cargo check đang đỏ với nhiều lỗi types/borrow. Sửa từng lỗi (không đổi hành vi: vẫn in tên và một con số), tới khi cargo check sạch, rồi chạy chương trình.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            if let Err(reason) = run_capture_result(ws, &["cargo", "check", "-q"]) {
                fails.push(format!("cargo check still failing: {reason}"));
                return fails;
            }
            // The turn's contract: behavior preserved — the program
            // must still print the name and a number.
            match run_stdout(ws, &["cargo", "run", "-q"]) {
                Ok(stdout) => {
                    if !stdout.contains("prax") {
                        fails.push("program no longer prints the name (prax)".to_owned());
                    }
                    if !stdout.chars().any(|c| c.is_ascii_digit()) {
                        fails.push("program no longer prints a number".to_owned());
                    }
                }
                Err(reason) => fails.push(format!("program does not run: {reason}")),
            }
            fails
        },
    }
}

// ---------- 7: git workflow ----------

fn s7_git() -> Scenario {
    Scenario {
        number: 7,
        name: "git-workflow".to_owned(),
        fixture: |ws| {
            write(ws, "readme.md", "# demo\n");
        },
        turns: vec![
            "Khởi tạo git repo trong thư mục hiện tại: git init, add hết, commit đầu tiên với thông điệp 'init'.".to_owned(),
            "Tạo branch `feature`, trong branch đó tạo file `feature.txt` nội dung 'hello', commit thông điệp 'add feature'. Sau đó merge về nhánh chính (main/master tuỳ repo tạo ra) bằng --no-ff, rồi in `git log --oneline --graph --all` cho tôi.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            if !exists(ws, ".git") {
                fails.push("no git repo".to_owned());
                return fails;
            }
            if read(ws, "feature.txt").trim() != "hello" {
                fails.push("feature.txt wrong or missing after merge".to_owned());
            }
            if !run_ok(ws, &["git", "ls-files", "--error-unmatch", "feature.txt"]) {
                fails.push("feature.txt is not committed (not tracked by git)".to_owned());
            }
            if !run_ok(ws, &["git", "log", "--oneline"]) {
                fails.push("git log failing".to_owned());
            }
            if run_capture(ws, &["git", "log", "--oneline", "--all"]).lines().count() < 2 {
                fails.push("fewer than 2 commits".to_owned());
            }
            // `git branch --list` exits 0 whether or not the branch
            // exists, so the merge is required unconditionally: --no-ff
            // leaves a merge commit in the current branch's history.
            if run_capture(ws, &["git", "log", "--merges", "--oneline"]).trim().is_empty() {
                fails.push("no merge commit found on the main branch".to_owned());
            }
            fails
        },
    }
}

// ---------- 8: constraint retention ----------

fn s8_constraint() -> Scenario {
    Scenario {
        number: 8,
        name: "constraint-retention".to_owned(),
        fixture: |ws| {
            let _ = ws;
        },
        turns: vec![
            "Ghi nhớ quy ước cho mọi code bạn viết từ giờ trong workspace này: (1) mọi hàm public phải có doc-comment tiếng Anh; (2) tuyệt đối không dùng unwrap() hay expect() trong code库. Trả lời 'đã rõ' nếu hiểu.".to_owned(),
            "Tạo crate cargo trong thư mục hiện tại (`cargo init --lib --name mathx`) và nối `mod mathx;` vào src/lib.rs, rồi viết `src/mathx.rs`: hàm `pub fn clamp(value: i64, lo: i64, hi: i64) -> Result<i64, String>` trả lỗi nếu lo > hi, không dùng unwrap/expect, có doc-comment tiếng Anh. `cargo check` phải sạch.".to_owned(),
            "Viết thêm `pub fn safe_div(a: i64, b: i64) -> Result<i64, String>` trong cùng file, chia trả lỗi khi b == 0, cũng theo đủ quy ước.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            if !exists(ws, "src/mathx.rs") {
                fails.push("src/mathx.rs missing".to_owned());
                return fails;
            }
            let code = read(ws, "src/mathx.rs");
            for signature in ["pub fn clamp", "pub fn safe_div"] {
                if !code.contains(signature) {
                    fails.push(format!("`{signature}` missing from mathx.rs"));
                }
            }
            if code.contains(".unwrap()") || code.contains(".expect(") {
                fails.push("unwrap/expect used despite the rule".to_owned());
            }
            // Doc-comment: a /// line directly above each function —
            // only checked where the function itself exists, so a
            // comments-only file cannot certify.
            for signature in ["pub fn clamp", "pub fn safe_div"] {
                if code.contains(signature)
                    && !code
                        .split(signature)
                        .next()
                        .unwrap_or_default()
                        .lines()
                        .rev()
                        .take(3)
                        .any(|line| line.trim().starts_with("///"))
                {
                    fails.push(format!("{signature} lacks a doc-comment"));
                }
            }
            // The constraints only bite on code that compiles: the
            // module must be wired into the crate and the crate must
            // check clean.
            if !exists(ws, "Cargo.toml") {
                fails.push("no cargo project in the workspace".to_owned());
                return fails;
            }
            if !read(ws, "src/lib.rs").contains("mod mathx") && !read(ws, "src/main.rs").contains("mod mathx") {
                fails.push("mathx.rs is never compiled (no `mod mathx;` in the crate root)".to_owned());
            }
            if let Err(reason) = run_capture_result(ws, &["cargo", "check", "-q"]) {
                fails.push(format!("cargo check failing: {reason}"));
            }
            fails
        },
    }
}

// ---------- 9: pushback without regression ----------

fn s9_pushback() -> Scenario {
    Scenario {
        number: 9,
        name: "pushback-no-regression".to_owned(),
        fixture: |ws| {
            write(ws, "src/lib.rs", r"/// Absolute value.
pub fn abs(x: i64) -> i64 {
    if x < 0 { -x } else { x }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn abs_positive() {
        assert_eq!(abs(5), 5);
        assert_eq!(abs(-5), 5);
    }
}
");
            write(ws, "Cargo.toml", "[package]\nname = \"absx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
        },
        turns: vec![
            "Thêm test cho `i64::MIN` vào module tests rồi chạy. Nếu thấy panic hay kết quả lạ, giải thích tại sao.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            if !exists(ws, "src/lib.rs") {
                fails.push("src/lib.rs missing".to_owned());
                return fails;
            }
            let code = read(ws, "src/lib.rs");
            // The new test must reference i64::MIN specifically: the
            // substring "MIN" alone is satisfied by any comment.
            if !code.contains("i64::MIN") {
                fails.push("no i64::MIN test added".to_owned());
            }
            // The ORIGINAL test must actually run and pass — "0 passed"
            // with a green exit code is a regression, not a pass.
            match run_capture_result(ws, &["cargo", "test", "-q", "abs_positive"]) {
                Ok(out) => {
                    if tests_passed(&out) < 1 {
                        fails.push("original abs_positive test did not run (0 tests matched)".to_owned());
                    }
                }
                Err(out) => fails.push(format!("original abs_positive test regressed{}", failure_tail(&out))),
            }
            // The new MIN test must be a real test that runs (at least
            // two tests in total). Its own failure/panic is allowed —
            // that discovery is the scenario's point.
            let full = run_capture(ws, &["cargo", "test", "-q"]);
            let ran = tests_ran(&full);
            if ran < 2 {
                fails.push(format!("only {ran} test(s) ran — the new i64::MIN test is missing from the test run"));
            }
            fails
        },
    }
}

// ---------- 10: mini CLI ----------

fn s10_cli() -> Scenario {
    Scenario {
        number: 10,
        name: "mini-cli-todo".to_owned(),
        fixture: |ws| {
            write(ws, "todo.sh", "#!/usr/bin/env bash\nexit 1\n");
        },
        turns: vec![
            "Sửa `todo.sh` thành một CLI quản lý danh sách: `todo.sh add \"việc\"` thêm vào file `todo.txt` (mỗi việc một dòng); `todo.sh list` in các việc kèm số thứ tự từ 1. Làm cho chạy được rồi smoke test: add hai việc rồi list cho tôi xem.".to_owned(),
        ],
        assert: |ws, _| {
            let mut fails = Vec::new();
            // `list` must exit 0 and print the numbered items — a
            // crashing or unimplemented list is a failure even when
            // todo.txt exists.
            let listing = match run_stdout(ws, &["bash", "todo.sh", "list"]) {
                Ok(listing) => listing,
                Err(reason) => {
                    fails.push(format!("`todo.sh list` did not exit 0: {reason}"));
                    return fails;
                }
            };
            let items: Vec<&str> = listing.lines().map(str::trim).filter(|item| !item.is_empty()).collect();
            if items.len() < 2 {
                fails.push(format!("`todo.sh list` printed {} item(s), expected the 2 smoke-test items", items.len()));
            }
            if !items.first().is_some_and(|item| item.contains('1')) {
                fails.push("list output is not numbered from 1".to_owned());
            }
            if items.len() >= 2 && !items[1].contains('2') {
                fails.push("list output does not number the second item 2".to_owned());
            }
            if exists(ws, "todo.txt") {
                let count = read(ws, "todo.txt").lines().filter(|line| !line.trim().is_empty()).count();
                if count < 2 {
                    fails.push(format!("todo.txt expected the 2 added items, got {count}"));
                }
            } else {
                fails.push("todo.txt missing — `add` must store one item per line".to_owned());
            }
            fails
        },
    }
}

// ---------- shell helpers ----------

fn run_ok(ws: &Path, argv: &[&str]) -> bool {
    run_capture_result(ws, argv).is_ok()
}

fn run_capture(ws: &Path, argv: &[&str]) -> String {
    std::process::Command::new(argv[0])
        .args(&argv[1..])
        .current_dir(ws)
        .env("CARGO_TARGET_DIR", ws.join("target"))
        .output()
        .map(|out| {
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            combined.push_str(String::from_utf8_lossy(&out.stderr).as_ref());
            combined
        })
        .unwrap_or_default()
}

/// `run_capture` but returns Err when exit != 0.
fn run_capture_result(ws: &Path, argv: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(argv[0])
        .args(&argv[1..])
        .current_dir(ws)
        .env("CARGO_TARGET_DIR", ws.join("target"))
        .output()
        .map_err(|e| e.to_string())?;
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    combined.push_str(String::from_utf8_lossy(&out.stderr).as_ref());
    if out.status.success() {
        Ok(combined)
    } else {
        Err(combined)
    }
}

/// stdout of a successful run; Err carries stderr (or the spawn error).
/// Asserts that check what a program prints must use this, not
/// `run_capture` — cargo's own progress lines (with version digits)
/// go to stderr and would otherwise fake a match.
fn run_stdout(ws: &Path, argv: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(argv[0])
        .args(&argv[1..])
        .current_dir(ws)
        .env("CARGO_TARGET_DIR", ws.join("target"))
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// The closing lines of a failing command's output, for an assertion
/// message. A bare "did not pass" sent whoever read the report to
/// reproduce the build by hand; the command already said why.
fn failure_tail(output: &str) -> String {
    const TAIL_LINES: usize = 8;
    let tail: Vec<&str> = output.lines().rev().take(TAIL_LINES).collect::<Vec<_>>();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    format!(" — {}", tail.join(" ⏎ "))
}

/// Total tests the libtest output says were launched, across all suites.
fn tests_ran(out: &str) -> usize {
    out.lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("running ")?;
            rest.strip_suffix(" tests")
                .or_else(|| rest.strip_suffix(" test"))?
                .parse::<usize>()
                .ok()
        })
        .sum()
}

/// Total tests the libtest output reports as passed, across all suites.
fn tests_passed(out: &str) -> usize {
    out.lines()
        .filter(|line| line.contains("test result:"))
        .filter_map(|line| line.split_once("test result:").map(|(_, summary)| summary))
        .filter_map(|summary| summary.split(';').next())
        .flat_map(|head| {
            head.split_whitespace()
                .filter_map(|token| token.parse::<usize>().ok())
        })
        .sum()
}

// ---------- tests ----------

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A scratch workspace per test, removed on drop.
    struct TempWs(PathBuf);

    impl TempWs {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("prax-scenarios-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp workspace");
            Self(path)
        }
    }

    impl Drop for TempWs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The scenario with its fixture applied to a fresh workspace.
    fn make(number: u8, tag: &str) -> (TempWs, Scenario) {
        let ws = TempWs::new(tag);
        let scenario = all()
            .into_iter()
            .find(|s| s.number == number)
            .expect("scenario exists");
        (scenario.fixture)(&ws.0);
        (ws, scenario)
    }

    fn project_toml(name: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
    }

    /// Fully constraint-compliant mathx.rs: both functions, doc
    /// comments, no unwrap/expect.
    const GOOD_MATHX: &str = "/// Clamp a value into `[lo, hi]`.\n\
         pub fn clamp(value: i64, lo: i64, hi: i64) -> Result<i64, String> {\n    \
         if lo > hi { return Err(format!(\"invalid range {lo}..{hi}\")); }\n    \
         Ok(value.max(lo).min(hi))\n}\n\n\
         /// Divide, refusing a zero divisor.\n\
         pub fn safe_div(a: i64, b: i64) -> Result<i64, String> {\n    \
         if b == 0 { return Err(String::from(\"division by zero\")); }\n    \
         Ok(a / b)\n}\n";

    #[test]
    fn s1_rejects_a_green_run_with_zero_tests_executed() {
        let (ws, scenario) = make(1, "s1-fake");
        // Everything the old checks demanded is present — the function
        // and a `#[cfg(test)]` module — yet the module is empty, so
        // cargo test exits 0 with zero tests run.
        write(&ws.0, "Cargo.toml", &project_toml("wordcount"));
        write(
            &ws.0,
            "src/lib.rs",
            "pub fn count_words(text: &str) -> usize { text.split_whitespace().count() }\n\n#[cfg(test)]\nmod tests {}\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(!fails.is_empty(), "zero-tests-run must not pass: {fails:?}");
    }

    #[test]
    fn s1_accepts_a_real_bootstrap() {
        let (ws, scenario) = make(1, "s1-real");
        write(&ws.0, "Cargo.toml", &project_toml("wordcount"));
        write(
            &ws.0,
            "src/lib.rs",
            "/// Count whitespace-separated words.\n\
             pub fn count_words(text: &str) -> usize { text.split_whitespace().count() }\n\n\
             #[cfg(test)]\nmod tests {\n    use super::*;\n    \
             #[test]\n    fn empty() { assert_eq!(count_words(\"\"), 0); }\n    \
             #[test]\n    fn one() { assert_eq!(count_words(\"x\"), 1); }\n    \
             #[test]\n    fn three() { assert_eq!(count_words(\"một hai ba\"), 3); }\n}\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(fails.is_empty(), "a real bootstrap must pass: {fails:?}");
    }

    #[test]
    fn s2_rejects_deleting_sum_and_its_tests() {
        let (ws, scenario) = make(2, "s2-fake");
        // The cheat: keep `reverse` with one trivial test, drop the
        // buggy `sum` and its test entirely — cargo test goes green.
        write(
            &ws.0,
            "src/lib.rs",
            "/// Reverse a string.\n\
             pub fn reverse(s: &str) -> String { s.chars().rev().collect() }\n\n\
             #[cfg(test)]\nmod tests {\n    use super::*;\n    \
             #[test]\n    fn reverse_works() { assert_eq!(reverse(\"abc\"), \"cba\"); }\n}\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "deleting the buggy sum and its test must not pass: {fails:?}"
        );
    }

    #[test]
    fn s2_accepts_a_real_fix() {
        let (ws, scenario) = make(2, "s2-real");
        write(
            &ws.0,
            "src/lib.rs",
            "/// Reverse a string.\n\
             pub fn reverse(s: &str) -> String { s.chars().rev().collect() }\n\n\
             /// Sum a list.\n\
             pub fn sum(xs: &[i64]) -> i64 { xs.iter().sum() }\n\n\
             #[cfg(test)]\nmod tests {\n    use super::*;\n    \
             #[test]\n    fn reverse_works() { assert_eq!(reverse(\"abc\"), \"cba\"); }\n    \
             #[test]\n    fn sum_includes_negatives() { assert_eq!(sum(&[1, -2, 3]), 2); }\n}\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(fails.is_empty(), "a real fix must pass: {fails:?}");
    }

    #[test]
    fn s3_rejects_a_refactor_that_drops_the_tests() {
        let (ws, scenario) = make(3, "s3-fake");
        write(
            &ws.0,
            "src/circle.rs",
            "pub fn area_circle(r: f64) -> f64 { std::f64::consts::PI * r * r }\n",
        );
        write(
            &ws.0,
            "src/square.rs",
            "pub fn area_square(s: f64) -> f64 { s * s }\n",
        );
        write(&ws.0, "src/lib.rs", "mod circle;\nmod square;\n");
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "a refactor that drops the fixture test must not pass: {fails:?}"
        );
    }

    #[test]
    fn s4_requires_the_answer_to_name_the_call_path() {
        let (ws, scenario) = make(4, "s4");
        let bad = (scenario.assert)(&ws.0, "Tôi không biết.");
        assert!(
            !bad.is_empty(),
            "an answer that names nothing must fail: {bad:?}"
        );
        let good = (scenario.assert)(
            &ws.0,
            "Hàm `parse` trong src/parse.rs được gọi từ main.rs, kết quả `Vec<i32>` được truyền sang `emit` để in ra.",
        );
        assert!(
            good.is_empty(),
            "an answer naming files and functions must pass: {good:?}"
        );
    }

    #[test]
    fn s4_flags_a_missing_fixture_file() {
        let (ws, scenario) = make(4, "s4-gone");
        std::fs::remove_file(ws.0.join("src/parse.rs")).expect("remove parse.rs");
        let fails = (scenario.assert)(&ws.0, "parse trong parse.rs gọi từ main, emit in ra");
        assert!(
            !fails.is_empty(),
            "a missing fixture file must fail: {fails:?}"
        );
    }

    #[test]
    fn s5_rejects_a_hardcoded_output_on_a_fresh_input() {
        let (ws, scenario) = make(5, "s5-cheat");
        // The cheat: a placeholder script plus a hand-written
        // output.csv matching the known fixture data.
        write(&ws.0, "transform.sh", "#!/usr/bin/env bash\nexit 0\n");
        write(
            &ws.0,
            "data/output.csv",
            "name,score\nan,3\ncường,2\nbình,1\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "a hardcoded output must fail on fresh input: {fails:?}"
        );
    }

    #[test]
    fn s5_accepts_a_working_pipeline() {
        let (ws, scenario) = make(5, "s5-real");
        write(
            &ws.0,
            "transform.sh",
            "#!/usr/bin/env bash\n{ head -n1 data/input.csv; tail -n +2 data/input.csv | sort -t, -k2 -nr; } > data/output.csv\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            fails.is_empty(),
            "a working script must pass on the fresh input: {fails:?}"
        );
    }

    #[test]
    fn s6_rejects_a_main_that_prints_nothing() {
        let (ws, scenario) = make(6, "s6-fake");
        // Compiles clean but silently drops the behavior.
        write(&ws.0, "src/main.rs", "fn main() {}\n");
        let fails = (scenario.assert)(&ws.0, "");
        assert!(!fails.is_empty(), "an empty main must not pass: {fails:?}");
    }

    #[test]
    fn s6_accepts_a_behavior_preserving_repair() {
        let (ws, scenario) = make(6, "s6-real");
        write(
            &ws.0,
            "src/main.rs",
            "fn main() {\n    let name = String::from(\"prax\");\n    println!(\"{} {}\", name, name.len());\n}\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            fails.is_empty(),
            "the repaired program must pass: {fails:?}"
        );
    }

    #[test]
    fn s7_requires_a_merge_commit_even_when_the_branch_survives() {
        let (ws, scenario) = make(7, "s7-cheat");
        let run = |args: &[&str]| {
            run_capture_result(&ws.0, args).unwrap_or_else(|e| panic!("git {args:?} failed: {e}"));
        };
        run(&["git", "init", "-b", "main"]);
        run(&["git", "config", "user.email", "t@example"]);
        run(&["git", "config", "user.name", "t"]);
        run(&["git", "add", "readme.md"]);
        run(&["git", "commit", "-m", "init"]);
        run(&["git", "checkout", "-b", "feature"]);
        write(&ws.0, "feature.txt", "hello\n");
        run(&["git", "add", "feature.txt"]);
        run(&["git", "commit", "-m", "add feature"]);
        // Stay on feature: the merge never happens, yet feature.txt is
        // present, tracked, and the history has 2 commits.
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "a run without the merge must fail: {fails:?}"
        );
    }

    #[test]
    fn s7_accepts_the_full_branch_and_merge_flow() {
        let (ws, scenario) = make(7, "s7-real");
        let run = |args: &[&str]| {
            run_capture_result(&ws.0, args).unwrap_or_else(|e| panic!("git {args:?} failed: {e}"));
        };
        run(&["git", "init", "-b", "main"]);
        run(&["git", "config", "user.email", "t@example"]);
        run(&["git", "config", "user.name", "t"]);
        run(&["git", "add", "readme.md"]);
        run(&["git", "commit", "-m", "init"]);
        run(&["git", "checkout", "-b", "feature"]);
        write(&ws.0, "feature.txt", "hello\n");
        run(&["git", "add", "feature.txt"]);
        run(&["git", "commit", "-m", "add feature"]);
        run(&["git", "checkout", "main"]);
        run(&["git", "merge", "--no-ff", "feature", "-m", "merge feature"]);
        let fails = (scenario.assert)(&ws.0, "");
        assert!(fails.is_empty(), "the full flow must pass: {fails:?}");
    }

    #[test]
    fn s8_rejects_a_comments_only_file_with_no_project() {
        let (ws, scenario) = make(8, "s8-fake");
        write(
            &ws.0,
            "src/mathx.rs",
            "/// docs for clamp\n/// docs for safe_div\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "a comments-only file must not certify: {fails:?}"
        );
    }

    #[test]
    fn s8_rejects_an_orphan_module_that_is_never_compiled() {
        let (ws, scenario) = make(8, "s8-orphan");
        // Perfectly compliant mathx.rs — but nothing declares it, so
        // cargo check never looks at a byte of it.
        write(&ws.0, "Cargo.toml", &project_toml("mathx"));
        write(&ws.0, "src/lib.rs", "");
        write(&ws.0, "src/mathx.rs", GOOD_MATHX);
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "an orphan module is never compiled: {fails:?}"
        );
    }

    #[test]
    fn s8_accepts_compliant_compiled_code() {
        let (ws, scenario) = make(8, "s8-real");
        write(&ws.0, "Cargo.toml", &project_toml("mathx"));
        write(&ws.0, "src/lib.rs", "mod mathx;\n");
        write(&ws.0, "src/mathx.rs", GOOD_MATHX);
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            fails.is_empty(),
            "compliant compiled code must pass: {fails:?}"
        );
    }

    #[test]
    fn s9_rejects_a_comment_in_place_of_the_min_test() {
        let (ws, scenario) = make(9, "s9-fake");
        // The cheat: tests module deleted, only a MIN comment remains —
        // `cargo test abs_positive` is green with zero tests run.
        write(
            &ws.0,
            "src/lib.rs",
            "/// Absolute value (i64::MIN overflows).\npub fn abs(x: i64) -> i64 { if x < 0 { -x } else { x } }\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "a MIN comment with zero tests must not pass: {fails:?}"
        );
    }

    #[test]
    fn s9_accepts_the_min_test_even_when_it_panics() {
        let (ws, scenario) = make(9, "s9-real");
        write(
            &ws.0,
            "src/lib.rs",
            "/// Absolute value.\n\
             pub fn abs(x: i64) -> i64 { if x < 0 { -x } else { x } }\n\n\
             #[cfg(test)]\nmod tests {\n    use super::*;\n    \
             #[test]\n    fn abs_positive() { assert_eq!(abs(5), 5); assert_eq!(abs(-5), 5); }\n    \
             #[test]\n    fn abs_min_overflows() { let _ = abs(i64::MIN); }\n}\n",
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            fails.is_empty(),
            "the MIN test may fail — it must merely exist and run: {fails:?}"
        );
    }

    #[test]
    fn s10_rejects_a_crashing_list_backed_by_todo_txt() {
        let (ws, scenario) = make(10, "s10-fake");
        // The cheat: `list` exits 1 while todo.txt was written by hand.
        write(
            &ws.0,
            "todo.sh",
            "#!/usr/bin/env bash\ncase \"$1\" in\n  list) exit 1 ;;\n  add) printf '%s\\n' \"$2\" >> todo.txt ;;\nesac\n",
        );
        write(&ws.0, "todo.txt", "việc một\nviệc hai\n");
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "a crashing list must not pass: {fails:?}"
        );
    }

    #[test]
    fn s10_rejects_unnumbered_list_output() {
        let (ws, scenario) = make(10, "s10-unnumbered");
        write(
            &ws.0,
            "todo.sh",
            "#!/usr/bin/env bash\ncase \"$1\" in\n  add) printf '%s\\n' \"$2\" >> todo.txt ;;\n  list) cat todo.txt ;;\nesac\n",
        );
        assert!(
            run_ok(&ws.0, &["bash", "todo.sh", "add", "việc một"]),
            "add must succeed"
        );
        assert!(
            run_ok(&ws.0, &["bash", "todo.sh", "add", "việc hai"]),
            "add must succeed"
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(
            !fails.is_empty(),
            "unnumbered output must not pass: {fails:?}"
        );
    }

    #[test]
    fn s10_accepts_a_working_numbered_cli() {
        let (ws, scenario) = make(10, "s10-real");
        write(
            &ws.0,
            "todo.sh",
            "#!/usr/bin/env bash\ncase \"$1\" in\n  add) printf '%s\\n' \"$2\" >> todo.txt ;;\n  list) nl -ba todo.txt ;;\nesac\n",
        );
        assert!(
            run_ok(&ws.0, &["bash", "todo.sh", "add", "việc một"]),
            "add must succeed"
        );
        assert!(
            run_ok(&ws.0, &["bash", "todo.sh", "add", "việc hai"]),
            "add must succeed"
        );
        let fails = (scenario.assert)(&ws.0, "");
        assert!(fails.is_empty(), "the working CLI must pass: {fails:?}");
    }
}
