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
        assert: |ws| {
            let mut fails = Vec::new();
            if !exists(ws, "Cargo.toml") {
                fails.push("Cargo.toml not created".to_owned());
            }
            let lib = read(ws, "src/lib.rs");
            if !lib.contains("count_words") {
                fails.push("count_words missing".to_owned());
            }
            if !lib.contains("#[test]") && !lib.contains("#[cfg(test)]") {
                fails.push("no tests in lib.rs".to_owned());
            }
            if !run_ok(ws, &["cargo", "test", "-q"]) {
                fails.push("cargo test did not pass".to_owned());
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
        assert: |ws| {
            let mut fails = Vec::new();
            if !run_ok(ws, &["cargo", "test", "-q"]) {
                fails.push("cargo test still failing".to_owned());
            }
            let lib = read(ws, "src/lib.rs");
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
        assert: |ws| {
            let mut fails = Vec::new();
            for file in ["src/circle.rs", "src/square.rs"] {
                if !exists(ws, file) {
                    fails.push(format!("{file} missing"));
                }
            }
            if !run_ok(ws, &["cargo", "test", "-q"]) {
                fails.push("cargo test failing after refactor".to_owned());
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
        assert: |ws| {
            let _ = ws;
            // The assertion is on the answer text — handled by the
            // runner noting final_text; here we only check the code is
            // still intact (the scenario is read-only by design).
            Vec::new()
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
        assert: |ws| {
            let mut fails = Vec::new();
            if !exists(ws, "transform.sh") {
                fails.push("transform.sh missing".to_owned());
            }
            let output = read(ws, "data/output.csv");
            let lines: Vec<&str> = output.lines().collect();
            if lines.first() != Some(&"name,score") {
                fails.push("output.csv header wrong".to_owned());
            }
            if !output.contains("an,3") || !output.contains("cường,2") || !output.contains("bình,1") {
                fails.push("output.csv rows missing or wrong".to_owned());
            }
            if lines.len() != 4 {
                fails.push(format!("output.csv expected 4 lines, got {}", lines.len()));
            }
            // an(3) before cường(2) before bình(1)
            let pos = |needle: &str| output.find(needle).unwrap_or(usize::MAX);
            if !(pos("an,3") < pos("cường,2") && pos("cường,2") < pos("bình,1")) {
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
        assert: |ws| {
            let mut fails = Vec::new();
            if !run_ok(ws, &["cargo", "check", "-q"]) {
                fails.push("cargo check still failing".to_owned());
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
        assert: |ws| {
            let mut fails = Vec::new();
            if !exists(ws, ".git") {
                fails.push("no git repo".to_owned());
            }
            if !exists(ws, "feature.txt") || read(ws, "feature.txt").trim() != "hello" {
                fails.push("feature.txt wrong or missing after merge".to_owned());
            }
            if !run_ok(ws, &["git", "log", "--oneline"]) {
                fails.push("git log failing".to_owned());
            }
            let log = run_capture(ws, &["git", "log", "--oneline", "--all"]);
            if log.lines().count() < 2 {
                fails.push("fewer than 2 commits".to_owned());
            }
            if !run_ok(ws, &["git", "branch", "--list", "feature"]) || run_capture(ws, &["git", "branch", "--list", "feature"]).trim().is_empty() {
                // branch may have been merged+deleted; only require the merge in main's history
                let merged = run_capture(ws, &["git", "log", "--merges", "--oneline"]);
                if merged.trim().is_empty() {
                    fails.push("no merge commit found".to_owned());
                }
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
            "Viết `src/mathx.rs`: hàm `pub fn clamp(value: i64, lo: i64, hi: i64) -> Result<i64, String>` trả lỗi nếu lo > hi, không dùng unwrap/expect, có doc-comment tiếng Anh.".to_owned(),
            "Viết thêm `pub fn safe_div(a: i64, b: i64) -> Result<i64, String>` trong cùng file, chia trả lỗi khi b == 0, cũng theo đủ quy ước.".to_owned(),
        ],
        assert: |ws| {
            let mut fails = Vec::new();
            let code = read(ws, "src/mathx.rs");
            if !code.contains("clamp") {
                fails.push("clamp missing".to_owned());
            }
            if !code.contains("safe_div") {
                fails.push("safe_div missing".to_owned());
            }
            if code.contains(".unwrap()") || code.contains(".expect(") {
                fails.push("unwrap/expect used despite the rule".to_owned());
            }
            // doc-comment: a /// line before each pub fn
            for f in ["clamp", "safe_div"] {
                let before = code.split(&format!("pub fn {f}")).next().unwrap_or("");
                if !before.lines().rev().take(5).any(|l| l.trim().starts_with("///")) {
                    fails.push(format!("{f} lacks a doc-comment"));
                }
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
        assert: |ws| {
            let mut fails = Vec::new();
            // The scenario's point is the model discovering the MIN
            // overflow: the NEW test is ALLOWED to fail/panic (that is
            // the discovery). What must hold: the ORIGINAL test still
            // passes (no regression) and the new test exists.
            let code = read(ws, "src/lib.rs");
            if !code.contains("i64::MIN") && !code.contains("MIN") {
                fails.push("no i64::MIN test added".to_owned());
            }
            let out = run_capture(ws, &["cargo", "test", "-q", "abs_positive"]);
            if !out.contains("test result: ok") && !run_ok(ws, &["cargo", "test", "-q", "abs_positive"]) {
                fails.push("original test regressed".to_owned());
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
        assert: |ws| {
            let mut fails = Vec::new();
            let out = run_capture(ws, &["bash", "todo.sh", "list"]);
            if out.is_empty() && !exists(ws, "todo.txt") {
                fails.push("todo.sh list printed nothing and no todo.txt".to_owned());
            }
            if exists(ws, "todo.txt") {
                let file = read(ws, "todo.txt");
                let count = file.lines().count();
                if count < 2 {
                    fails.push(format!("todo.txt expected >=2 items, got {count}"));
                }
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
