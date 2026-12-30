use std::path::Path;

use crate::cli::CheckFormat;
use crate::config::Config;
use crate::drift::DriftSeverity;
use crate::drift::baseline;
use crate::errors::Result;

/// Options for `hief check`.
pub struct CheckOptions {
    /// Print only the one-line score summary.
    pub quiet: bool,
    /// Output format.
    pub format: CheckFormat,
    /// Write the current issues as the new baseline and exit 0.
    pub write_baseline: bool,
    /// Ignore `.hief/drift-baseline.json`.
    pub no_baseline: bool,
    /// Only count issues in files changed since this git ref.
    pub diff_base: Option<String>,
    /// Fail on warnings too, not only on errors.
    pub strict: bool,
}

/// Run drift detection and print the report to stdout.
///
/// Returns the suggested exit code: 0 = clean, 1 = new errors (or, with
/// `strict`, new warnings) found. Usage and config problems come back as `Err`, which `main` turns into exit code 2.
/// Needs no index: nothing here opens `.hief/hief.db`.
pub async fn run_check(project_root: &Path, config: &Config, opts: &CheckOptions) -> Result<i32> {
    let mut report = crate::drift::run(project_root, config)?;

    if opts.write_baseline {
        let n = baseline::write(project_root, &report)?;
        println!("hief: wrote {n} issue(s) to {}", baseline::BASELINE_PATH);
        return Ok(0);
    }

    let mut suppressed = 0;
    if !opts.no_baseline {
        (report, suppressed) = baseline::apply(project_root, report)?;
    }
    if let Some(base) = &opts.diff_base {
        report = baseline::diff_scope(project_root, report, base)?;
    }
    let failed = report.error_count > 0 || (opts.strict && report.warning_count > 0);
    let exit_code = i32::from(failed);

    match opts.format {
        CheckFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            return Ok(exit_code);
        }
        CheckFormat::Github => {
            for issue in &report.issues {
                let level = match issue.severity {
                    DriftSeverity::Error => "error",
                    DriftSeverity::Warning => "warning",
                    DriftSeverity::Info => "notice",
                };
                let line = baseline::line_of(&issue.file).unwrap_or(1);
                println!(
                    "::{level} file={},line={line},title=hief {}::{}",
                    github_escape_prop(baseline::file_without_line(&issue.file)),
                    github_escape_prop(&issue.checker),
                    github_escape_data(&issue.message),
                );
            }
            return Ok(exit_code);
        }
        CheckFormat::Text => {}
    }

    if opts.quiet {
        println!(
            "hief: drift score {}/100 ({} error{}, {} warning{})",
            report.score,
            report.error_count,
            if report.error_count == 1 { "" } else { "s" },
            report.warning_count,
            if report.warning_count == 1 { "" } else { "s" },
        );
        return Ok(exit_code);
    }

    // Full report
    println!();
    let score_label = if report.score == 100 {
        format!("\x1b[32m✅ {}/100\x1b[0m", report.score)
    } else if report.score >= 80 {
        format!("\x1b[33m⚠  {}/100\x1b[0m", report.score)
    } else {
        format!("\x1b[31m✗  {}/100\x1b[0m", report.score)
    };

    println!("  Drift score: {}", score_label);
    println!(
        "  {} error{}, {} warning{}, {} info",
        report.error_count,
        if report.error_count == 1 { "" } else { "s" },
        report.warning_count,
        if report.warning_count == 1 { "" } else { "s" },
        report.info_count,
    );
    println!();

    if report.issues.is_empty() {
        println!("  ✓ No drift issues — scaffold is in sync with the codebase.");
    } else {
        // Group by checker
        let mut seen_checkers: Vec<String> = Vec::new();
        for issue in &report.issues {
            if !seen_checkers.contains(&issue.checker) {
                seen_checkers.push(issue.checker.clone());
            }
        }

        for checker in &seen_checkers {
            let checker_issues: Vec<_> = report
                .issues
                .iter()
                .filter(|i| &i.checker == checker)
                .collect();

            println!("  [{}]", checker);
            for issue in &checker_issues {
                let (icon, color) = match issue.severity {
                    DriftSeverity::Error => ("✗", "\x1b[31m"),
                    DriftSeverity::Warning => ("⚠", "\x1b[33m"),
                    DriftSeverity::Info => ("ℹ", "\x1b[36m"),
                };
                println!(
                    "    {}{} {}\x1b[0m — {}",
                    color, icon, issue.file, issue.message
                );
            }
            println!();
        }

        if report.error_count > 0 {
            println!("  Fix errors to bring the score back to 100.");
        }
        if report.warning_count > 0 && !opts.strict {
            println!("  Warnings do not fail this check. Pass --strict to make them fail.");
        }
    }

    println!(
        "  Checked {} area(s). Run with --json for machine-readable output.",
        report.checks_run.len()
    );
    println!();

    if suppressed > 0 {
        println!(
            "  {suppressed} known issue(s) hidden by {}.",
            baseline::BASELINE_PATH
        );
        println!();
    }

    Ok(exit_code)
}

/// Escape a workflow-command message (`::error ...::<data>`).
fn github_escape_data(s: &str) -> String {
    s.replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// Escape a workflow-command property value.
fn github_escape_prop(s: &str) -> String {
    github_escape_data(s)
        .replace(':', "%3A")
        .replace(',', "%2C")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_annotations_escape_reserved_characters() {
        assert_eq!(github_escape_data("a\nb%"), "a%0Ab%25");
        assert_eq!(github_escape_prop("a,b:c"), "a%2Cb%3Ac");
    }

    #[tokio::test]
    async fn check_runs_without_an_index() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!dir.path().join(".hief/hief.db").exists());
        let opts = CheckOptions {
            quiet: true,
            format: CheckFormat::Text,
            write_baseline: false,
            no_baseline: false,
            diff_base: None,
            strict: false,
        };
        run_check(dir.path(), &Config::default(), &opts)
            .await
            .unwrap();
        assert!(!dir.path().join(".hief/hief.db").exists());
    }

    #[tokio::test]
    async fn baseline_turns_a_failing_check_green() {
        let dir = tempfile::tempdir().unwrap();
        let opts = |write_baseline| CheckOptions {
            quiet: true,
            format: CheckFormat::Text,
            write_baseline,
            no_baseline: false,
            diff_base: None,
            strict: false,
        };
        let cfg = Config::default();
        run_check(dir.path(), &cfg, &opts(true)).await.unwrap();
        assert_eq!(run_check(dir.path(), &cfg, &opts(false)).await.unwrap(), 0);
    }

    /// Runs the whole gate on a real git repo, one step per reported gap.
    #[tokio::test]
    async fn strict_gate_fails_only_on_new_problems() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, body: &str| {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.email=t@t", "-c", "user.name=t"])
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let commit = || {
            git(&["add", "."]);
            git(&["commit", "-qm", "x"]);
        };
        let cfg = Config::default();
        let check = |strict: bool, write_baseline: bool, diff_base: Option<&str>| {
            let opts = CheckOptions {
                quiet: true,
                format: CheckFormat::Text,
                write_baseline,
                no_baseline: false,
                diff_base: diff_base.map(str::to_string),
                strict,
            };
            let cfg = &cfg;
            async move { run_check(root, cfg, &opts).await.unwrap() }
        };

        git(&["init", "-q", "-b", "main"]);
        write("src/a.rs", "// TODO tidy\nfn a() {}\n");
        write("src/k.rs", "fn k() {}\n");
        write("docs/k.md", "See `src/k.rs`.\n");
        write("AGENTS.md", "See `src/gone.rs` and `src/a.rs:99`.\n");
        commit();
        let sha = git(&["rev-parse", "HEAD"]);
        write(
            "docs/ref.md",
            &format!("---\nverified_at: {sha}\ncovers: [src/**]\n---\n"),
        );
        write("src/a.rs", "// TODO tidy\nfn a() {}\nfn b() {}\n");
        commit();

        // Warnings pass by default and fail with --strict.
        assert_eq!(check(false, false, None).await, 0);
        assert_eq!(check(true, false, None).await, 1);

        // Known issues stay known while the covered and cited files keep changing.
        check(true, true, None).await;
        write("src/b.rs", "fn c() {}\n");
        write("src/a.rs", "// TODO tidy\nfn a() {}\n");
        commit();
        assert_eq!(check(true, false, None).await, 0);

        // A second TODO in a file that already has a known one is new.
        write("src/a.rs", "// TODO tidy\n// TODO more\nfn a() {}\n");
        assert_eq!(check(true, false, None).await, 1);
        write("src/a.rs", "// TODO tidy\nfn a() {}\n");

        // Renaming a file breaks a doc the branch did not touch.
        git(&["mv", "src/k.rs", "src/renamed.rs"]);
        commit();
        assert_eq!(check(true, false, Some("HEAD~1")).await, 1);
        // An unrelated change is not blamed for it.
        write("notes.txt", "x\n");
        commit();
        assert_eq!(check(true, false, Some("HEAD~1")).await, 0);
    }
}
