use cargo_warden::checks::file_length::{
    FileLengthOptions, check_file_length, check_file_length_with_options, count_effective_lines,
};
use cargo_warden::config::LineCountMode;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn test_file_length_pass() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("short.rs");

    fs::write(&file, "line 1\nline 2\nline 3\n").unwrap();

    let res = check_file_length(&[dir.path().to_path_buf()], 10, &["rs".to_string()], &[]);
    assert!(res.is_ok());
    let reports = res.unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].lines, 3);
}

#[test]
fn test_file_length_exceed() {
    let dir = tempdir().unwrap();
    let file = dir.path().join("long.rs");

    let content: String = (0..20).map(|i| format!("line {i}\n")).collect();
    fs::write(&file, content).unwrap();

    let res = check_file_length(&[dir.path().to_path_buf()], 10, &["rs".to_string()], &[]);
    assert!(res.is_err());
    assert!(
        res.unwrap_err()
            .to_string()
            .contains("Maximum file line count exceeded")
    );
}

#[test]
fn test_multiple_extensions_ignore_patterns_and_descending_sort() {
    let dir = tempdir().unwrap();
    let ignored = dir.path().join("target");
    fs::create_dir_all(&ignored).unwrap();

    fs::write(dir.path().join("a.rs"), "1\n2\n").unwrap();
    fs::write(dir.path().join("b.slint"), "1\n2\n3\n4\n5\n").unwrap();
    fs::write(dir.path().join("README"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
    fs::write(ignored.join("huge.rs"), "1\n".repeat(100)).unwrap();

    let reports = check_file_length(
        &[dir.path().to_path_buf()],
        10,
        &[".rs".to_string(), "slint".to_string()],
        &["target".to_string()],
    )
    .unwrap();

    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].lines, 5);
    assert_eq!(reports[1].lines, 2);
}

#[test]
fn test_gitignore_and_glob_patterns_respected() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join(".gitignore"),
        "ignored_dir/\n*.ignored.rs\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("ignored_dir")).unwrap();
    fs::create_dir_all(dir.path().join("gen")).unwrap();

    let huge = "fn a() {}\n".repeat(30);
    fs::write(dir.path().join("ignored_dir/big.rs"), &huge).unwrap();
    fs::write(dir.path().join("foo.ignored.rs"), &huge).unwrap();
    fs::write(dir.path().join("gen/auto.pb.rs"), &huge).unwrap();
    fs::write(dir.path().join("keep.rs"), "fn ok() {}\n").unwrap();

    let exts = vec!["rs".to_string()];
    let globs = vec!["**/*.pb.rs".to_string()];

    // With respect_gitignore = true and glob ignore, only keep.rs is checked
    let reports = check_file_length_with_options(
        &[dir.path().to_path_buf()],
        &FileLengthOptions {
            base_dir: dir.path(),
            max_lines: 10,
            extensions: &exts,
            ignore_patterns: &globs,
            mode: LineCountMode::Physical,
            respect_gitignore: true,
            changeset: None,
            emit_text: false,
        },
    )
    .unwrap();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].path.ends_with("keep.rs"));

    // With respect_gitignore = false, ignored_dir/big.rs and foo.ignored.rs are scanned and fail
    let res = check_file_length_with_options(
        &[dir.path().to_path_buf()],
        &FileLengthOptions {
            base_dir: dir.path(),
            max_lines: 10,
            extensions: &exts,
            ignore_patterns: &globs,
            mode: LineCountMode::Physical,
            respect_gitignore: false,
            changeset: None,
            emit_text: false,
        },
    );
    assert!(res.is_err());
}

#[test]
fn test_effective_lines_sloc_calculation_and_threshold() {
    let rust_src = r##"
// single line comment
/// doc comment
/* block comment
   /* nested block comment */
   still in block comment
*/

pub fn demo() {
    let url = "https://example.com"; // trailing comment counts as 1
    let raw = r#"/* not a comment */"#;
    let x = 1;
}
"##;
    // Code lines: pub fn demo(), let url = ..., let raw = ..., let x = 1;, } => 5
    assert_eq!(count_effective_lines(rust_src, "rs"), 5);

    let toml_src = "# comment\n\n[package]\nname = \"x\" # inline\n";
    assert_eq!(count_effective_lines(toml_src, "toml"), 2);

    let dir = tempdir().unwrap();
    let heavily_commented = format!("{}{}", "// comment\n\n".repeat(20), "pub fn tiny() {}\n");
    fs::write(dir.path().join("commented.rs"), heavily_commented).unwrap();

    let exts = vec!["rs".to_string()];
    // Physical lines (41 > 5) fails
    assert!(
        check_file_length_with_options(
            &[dir.path().to_path_buf()],
            &FileLengthOptions {
                base_dir: Path::new("."),
                max_lines: 5,
                extensions: &exts,
                ignore_patterns: &[],
                mode: LineCountMode::Physical,
                respect_gitignore: true,
                changeset: None,
                emit_text: false,
            },
        )
        .is_err()
    );

    // Effective SLOC (1 <= 5) passes
    let reports = check_file_length_with_options(
        &[dir.path().to_path_buf()],
        &FileLengthOptions {
            base_dir: Path::new("."),
            max_lines: 5,
            extensions: &exts,
            ignore_patterns: &[],
            mode: LineCountMode::Effective,
            respect_gitignore: true,
            changeset: None,
            emit_text: false,
        },
    )
    .unwrap();
    assert_eq!(reports[0].effective_lines, 1);
    assert_eq!(reports[0].physical_lines, 41);
    assert_eq!(reports[0].lines, 1);
}

#[test]
fn test_cuda_effective_lines_and_threshold() {
    let cuda_src = r##"
// single line comment
/* multi-line
   block comment
*/

__global__ void saxpy(int n, float a, float *x, float *y) {
    const char *s = R"(/* not a comment */)"; // trailing comment counts as 1
    const char *ptx = R"ptx(
// not a comment
mov.u32 %r1, %tid.x;
)ptx";
    /* non-nested /* block comment ends here */
    if (n > 0) y[0] = a * x[0];
}
"##;
    // Code lines:
    // 1. __global__ void saxpy(...) {
    // 2. const char *s = R"(/* not a comment */)"; // ...
    // 3. const char *ptx = R"ptx(
    // 4. // not a comment
    // 5. mov.u32 %r1, %tid.x;
    // 6. )ptx";
    // 7. if (n > 0) y[0] = a * x[0];
    // 8. }
    assert_eq!(count_effective_lines(cuda_src, "cu"), 8);
    assert_eq!(count_effective_lines(cuda_src, "CU"), 8);

    let header_src =
        "// header comment\n/* block */\n__device__ float square(float v) { return v * v; }\n";
    assert_eq!(count_effective_lines(header_src, "cuh"), 1);

    let dir = tempdir().unwrap();
    let cu_file = format!(
        "{}{}",
        "// comment\n\n".repeat(10),
        "__global__ void k() {}\n"
    );
    let cuh_file = format!(
        "{}{}",
        "/* doc\n * line\n */\n".repeat(4),
        "__device__ int f() { return 1; }\n"
    );
    fs::write(dir.path().join("kernel.cu"), cu_file).unwrap();
    fs::write(dir.path().join("kernel.cuh"), cuh_file).unwrap();

    let exts = vec!["cu".to_string(), "cuh".to_string()];

    // Physical lines (kernel.cu: 21, kernel.cuh: 13) exceed 5
    assert!(
        check_file_length_with_options(
            &[dir.path().to_path_buf()],
            &FileLengthOptions {
                base_dir: dir.path(),
                max_lines: 5,
                extensions: &exts,
                ignore_patterns: &[],
                mode: LineCountMode::Physical,
                respect_gitignore: true,
                changeset: None,
                emit_text: false,
            },
        )
        .is_err()
    );

    // Effective SLOC (1 <= 5 for both) passes
    let reports = check_file_length_with_options(
        &[dir.path().to_path_buf()],
        &FileLengthOptions {
            base_dir: dir.path(),
            max_lines: 5,
            extensions: &exts,
            ignore_patterns: &[],
            mode: LineCountMode::Effective,
            respect_gitignore: true,
            changeset: None,
            emit_text: false,
        },
    )
    .unwrap();
    assert_eq!(reports.len(), 2);
    assert!(
        reports
            .iter()
            .all(|r| r.effective_lines == 1 && r.lines == 1)
    );

    // Effective lines exceed threshold when max_lines = 0
    assert!(
        check_file_length_with_options(
            &[dir.path().to_path_buf()],
            &FileLengthOptions {
                base_dir: dir.path(),
                max_lines: 0,
                extensions: &exts,
                ignore_patterns: &[],
                mode: LineCountMode::Effective,
                respect_gitignore: true,
                changeset: None,
                emit_text: false,
            },
        )
        .is_err()
    );
}

#[test]
fn test_kotlin_effective_lines_and_threshold() {
    let kt_src = r##"
// single line comment
/** KDoc comment
 *  details
 */
/* outer
   /* nested block comment */
   still in outer comment
*/

fun demo() {
    val url = "https://example.com" // trailing comment counts as 1
    val raw = """
// not a comment
/* also not a comment */
"""
    val trailing = """foo""""
}
"##;
    // Code lines:
    // 1. fun demo() {
    // 2. val url = "https://example.com" // ...
    // 3. val raw = """
    // 4. // not a comment
    // 5. /* also not a comment */
    // 6. """
    // 7. val trailing = """foo""""
    // 8. }
    assert_eq!(count_effective_lines(kt_src, "kt"), 8);
    assert_eq!(count_effective_lines(kt_src, "kts"), 8);

    // Ensure closing of """foo"""" actually exited raw string mode before the comment below.
    let kt_trailing_comment =
        "val s = \"\"\"foo\"\"\"\"\n// comment after trailing quote\nval x = 1\n";
    assert_eq!(count_effective_lines(kt_trailing_comment, "kt"), 2);

    let dir = tempdir().unwrap();
    let kt_file = format!("{}{}", "// comment\n\n".repeat(10), "fun main() {}\n");
    let kts_file = format!(
        "{}{}",
        "/* outer /* inner */ outer */\n".repeat(6),
        "println(\"hi\")\n"
    );
    fs::write(dir.path().join("Main.kt"), kt_file).unwrap();
    fs::write(dir.path().join("build.gradle.kts"), kts_file).unwrap();

    let exts = vec!["kt".to_string(), "kts".to_string()];

    // Physical lines (Main.kt: 21, build.gradle.kts: 7) exceed 5
    assert!(
        check_file_length_with_options(
            &[dir.path().to_path_buf()],
            &FileLengthOptions {
                base_dir: dir.path(),
                max_lines: 5,
                extensions: &exts,
                ignore_patterns: &[],
                mode: LineCountMode::Physical,
                respect_gitignore: true,
                changeset: None,
                emit_text: false,
            },
        )
        .is_err()
    );

    // Effective SLOC (1 <= 5 for both) passes
    let reports = check_file_length_with_options(
        &[dir.path().to_path_buf()],
        &FileLengthOptions {
            base_dir: dir.path(),
            max_lines: 5,
            extensions: &exts,
            ignore_patterns: &[],
            mode: LineCountMode::Effective,
            respect_gitignore: true,
            changeset: None,
            emit_text: false,
        },
    )
    .unwrap();
    assert_eq!(reports.len(), 2);
    assert!(
        reports
            .iter()
            .all(|r| r.effective_lines == 1 && r.lines == 1)
    );

    // Effective lines exceed threshold when max_lines = 0
    assert!(
        check_file_length_with_options(
            &[dir.path().to_path_buf()],
            &FileLengthOptions {
                base_dir: dir.path(),
                max_lines: 0,
                extensions: &exts,
                ignore_patterns: &[],
                mode: LineCountMode::Effective,
                respect_gitignore: true,
                changeset: None,
                emit_text: false,
            },
        )
        .is_err()
    );
}
