use std::fs::{self, File};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tempfile::TempDir;

use crate::adapters;
use crate::config::VerificationConfig;
use crate::model::{KillLocation, Mutant, OracleKind, Outcome};

pub struct Execution {
    pub outcome: Outcome,
    pub command: Vec<String>,
    pub returncode: Option<i32>,
    pub elapsed_seconds: f64,
    pub output: String,
    pub diagnostic: Option<String>,
    pub kill: Option<KillLocation>,
}

/// Checkout and build locations for one mutation worker.
#[derive(Clone, Copy)]
pub struct Worker<'a> {
    pub index: usize,
    pub source: &'a std::path::Path,
    pub target: &'a std::path::Path,
}

/// Substitute the mutant ID, package, module and function, and the worker index,
/// source and target paths. Values inserted into the template remain literal.
///
/// `{module}` is the Verus module path of the mutated file, derived from its
/// path below `src/` (`src/a/b.rs` and `src/a/b/mod.rs` give `a::b`). For
/// `lib.rs` and `main.rs` it is the package's crate name. `{function}` is the
/// mutated function, empty for manual mutants.
pub fn expand(template: &[String], mutant: &Mutant, worker: Worker<'_>) -> Vec<String> {
    let module = module_path(mutant);
    let index = worker.index.to_string();
    let source = worker.source.to_string_lossy();
    let target = worker.target.to_string_lossy();
    let tokens: [(&str, &str); 7] = [
        ("{id}", &mutant.id),
        (
            "{package}",
            mutant.oracle.package.as_deref().unwrap_or(&mutant.package),
        ),
        ("{module}", &module),
        ("{function}", mutant.function.as_deref().unwrap_or("")),
        ("{worker}", &index),
        ("{source}", &source),
        ("{target}", &target),
    ];
    template
        .iter()
        .map(|part| {
            let mut remaining = part.as_str();
            let mut result = String::with_capacity(remaining.len());
            while let Some((literal, tail)) = remaining.split_once('{') {
                result.push_str(literal);
                if let Some((value, rest)) = tokens.iter().find_map(|(token, value)| {
                    tail.strip_prefix(&token[1..]).map(|rest| (*value, rest))
                }) {
                    result.push_str(value);
                    remaining = rest;
                } else {
                    result.push('{');
                    remaining = tail;
                }
            }
            result.push_str(remaining);
            result
        })
        .collect()
}

fn module_path(mutant: &Mutant) -> String {
    let components: Vec<_> = mutant
        .file
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    let below_src = match components.iter().rposition(|part| part == "src") {
        Some(index) => &components[index + 1..],
        None => &components[..],
    };
    let mut parts: Vec<String> = below_src.to_vec();
    if let Some(last) = parts.last_mut() {
        *last = last.strip_suffix(".rs").unwrap_or(last).to_owned();
    }
    if matches!(parts.last().map(String::as_str), Some("mod")) {
        parts.pop();
    }
    if parts.len() == 1 && matches!(parts[0].as_str(), "lib" | "main") {
        return mutant.package.replace('-', "_");
    }
    parts.join("::")
}

pub fn command_for(
    mutant: &Mutant,
    verification: &VerificationConfig,
    worker: Worker<'_>,
) -> Result<Vec<String>> {
    let template = if mutant.oracle.command.is_empty() {
        &verification.command
    } else {
        &mutant.oracle.command
    };
    anyhow::ensure!(
        !template.is_empty(),
        "mutant {} has an empty oracle command",
        mutant.id
    );
    Ok(expand(template, mutant, worker))
}

pub fn execute(
    source: &std::path::Path,
    target: &std::path::Path,
    mutant: &Mutant,
    verification: &VerificationConfig,
    worker: usize,
) -> Result<Execution> {
    let command = command_for(
        mutant,
        verification,
        Worker {
            index: worker,
            source,
            target,
        },
    )?;
    let raw = run_process(source, target, &command, verification.timeout_seconds)?;
    let (outcome, diagnostic) = classify(mutant, raw.returncode, raw.timed_out, &raw.output);
    let kill = (outcome == Outcome::KilledByProof)
        .then(|| adapters::kill_location(&raw.output))
        .flatten();
    Ok(Execution {
        outcome,
        kill,
        command,
        returncode: raw.returncode,
        elapsed_seconds: raw.elapsed_seconds,
        output: raw.output,
        diagnostic,
    })
}

/// Command template for redundancy operators.
pub fn redundancy_template(verification: &VerificationConfig) -> &[String] {
    if !verification.redundancy_command.is_empty() {
        &verification.redundancy_command
    } else if !verification.baseline_command.is_empty() {
        &verification.baseline_command
    } else {
        &verification.command
    }
}

pub fn redundancy_command_for(
    mutant: &Mutant,
    verification: &VerificationConfig,
    worker: Worker<'_>,
    package: &str,
) -> Vec<String> {
    let mut scoped = mutant.clone();
    scoped.oracle.package = Some(package.to_owned());
    expand(redundancy_template(verification), &scoped, worker)
}

/// Verifies the mutated tree package by package (the defining crate first,
/// then its dependents), stopping at the first package that does not verify.
/// The mutant survives only if every package verifies, and the result lists the
/// packages that ran.
pub fn execute_redundancy(
    source: &std::path::Path,
    target: &std::path::Path,
    mutant: &Mutant,
    verification: &VerificationConfig,
    worker: usize,
    packages: &[String],
) -> Result<(Execution, Vec<String>)> {
    let mut output = String::new();
    let mut elapsed = 0.0;
    let mut ran = Vec::new();
    let mut first_command = Vec::new();
    for package in packages {
        let command = redundancy_command_for(
            mutant,
            verification,
            Worker {
                index: worker,
                source,
                target,
            },
            package,
        );
        let raw = run_process(source, target, &command, verification.timeout_seconds)?;
        elapsed += raw.elapsed_seconds;
        output.push_str(&format!(
            "==== {} ====\n{}\n",
            command.join(" "),
            raw.output
        ));
        ran.push(package.clone());
        if first_command.is_empty() {
            first_command = command;
        }
        let (outcome, diagnostic) = classify(mutant, raw.returncode, raw.timed_out, &raw.output);
        if outcome != Outcome::Survived {
            let kill = (outcome == Outcome::KilledByProof)
                .then(|| adapters::kill_location(&raw.output))
                .flatten();
            return Ok((
                Execution {
                    outcome,
                    kill,
                    command: first_command,
                    returncode: raw.returncode,
                    elapsed_seconds: elapsed,
                    output,
                    diagnostic,
                },
                ran,
            ));
        }
    }
    Ok((
        Execution {
            outcome: Outcome::Redundant,
            kill: None,
            command: first_command,
            returncode: Some(0),
            elapsed_seconds: elapsed,
            output,
            diagnostic: None,
        },
        ran,
    ))
}

/// Runs a clean baseline and writes its whole output to `log`, whether it
/// passes or not, so a failing baseline can be diagnosed from the file. A
/// failure's error names the log and quotes the output from its first
/// `error` line (compilers and Verus print notes after the errors, so the
/// tail alone often shows none).
pub fn baseline(
    source: &std::path::Path,
    target: &std::path::Path,
    command: &[String],
    timeout_seconds: u64,
    kind: &OracleKind,
    required_test_count: Option<usize>,
    log: &std::path::Path,
) -> Result<String> {
    let raw = run_process(source, target, command, timeout_seconds)?;
    fs::write(log, &raw.output)
        .with_context(|| format!("writing baseline log {}", log.display()))?;
    anyhow::ensure!(
        !raw.timed_out,
        "baseline timed out: {}\nfull output: {}",
        command.join(" "),
        log.display()
    );
    anyhow::ensure!(
        raw.returncode == Some(0),
        "baseline failed: {}\nfull output: {}\n{}",
        command.join(" "),
        log.display(),
        error_excerpt(&raw.output, 4000)
    );
    if kind == &OracleKind::Verus {
        anyhow::ensure!(
            adapters::has_positive_verification(&raw.output),
            "Verus baseline completed without a positive verification summary: {}\nfull output: {}",
            command.join(" "),
            log.display()
        );
    }
    if kind == &OracleKind::Test {
        let passed = passed_test_count(&raw.output);
        let required = required_test_count.unwrap_or(1);
        anyhow::ensure!(
            passed >= required,
            "test baseline passed {passed} tests, expected at least {required}"
        );
    }
    Ok(raw.output)
}

struct RawExecution {
    returncode: Option<i32>,
    timed_out: bool,
    elapsed_seconds: f64,
    output: String,
}

fn run_process(
    source: &std::path::Path,
    target: &std::path::Path,
    command: &[String],
    timeout_seconds: u64,
) -> Result<RawExecution> {
    fs::create_dir_all(target)?;
    let capture = TempDir::new().context("creating command-output directory")?;
    let output_path = capture.path().join("combined.log");
    let stdout = File::create(&output_path)?;
    let stderr = stdout.try_clone()?;
    let started = Instant::now();
    let finished = crate::process::run_with_timeout(
        Command::new(&command[0])
            .args(&command[1..])
            .current_dir(source)
            .env("CARGO_TARGET_DIR", target)
            .env("CARGO_TERM_COLOR", "never")
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr)),
        Duration::from_secs(timeout_seconds),
    )
    .with_context(|| format!("spawning {}", command.join(" ")))?;
    let (returncode, timed_out) = match finished.status {
        Some(status) => (status.code(), false),
        None => (None, true),
    };
    let output = fs::read_to_string(output_path)?;
    Ok(RawExecution {
        returncode,
        timed_out,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        output,
    })
}

fn classify(
    mutant: &Mutant,
    returncode: Option<i32>,
    timed_out: bool,
    output: &str,
) -> (Outcome, Option<String>) {
    if timed_out {
        return (Outcome::Timeout, Some("oracle timed out".into()));
    }
    if returncode == Some(0) {
        return (Outcome::Survived, None);
    }
    match mutant.oracle.kind {
        OracleKind::Verus => {
            // A verification command may compose Verus with executable
            // positive witnesses. Their failure is a semantic kill, not an
            // infrastructure error.
            if output.contains("test result: FAILED") {
                (Outcome::KilledByTest, first_error(output))
            } else if let Some(kind) = adapters::proof_failure(output) {
                (Outcome::KilledByProof, Some(kind.into()))
            } else if adapters::looks_invalid(output) {
                (Outcome::Invalid, first_error(output))
            } else {
                (Outcome::InfrastructureFailure, first_error(output))
            }
        }
        OracleKind::Test => {
            if output.contains("running 0 tests") {
                (
                    Outcome::Invalid,
                    Some("test oracle selected zero tests".into()),
                )
            } else if output.contains("test result: FAILED") {
                (Outcome::KilledByTest, first_error(output))
            } else {
                (Outcome::InfrastructureFailure, first_error(output))
            }
        }
        OracleKind::Command => {
            if mutant
                .oracle
                .invalid_pattern
                .as_ref()
                .is_some_and(|pattern| output.contains(pattern))
            {
                (Outcome::Invalid, mutant.oracle.invalid_pattern.clone())
            } else if mutant
                .oracle
                .expected_pattern
                .as_ref()
                .is_some_and(|pattern| output.contains(pattern))
            {
                (
                    Outcome::KilledByPolicy,
                    mutant.oracle.expected_pattern.clone(),
                )
            } else {
                (Outcome::InfrastructureFailure, first_error(output))
            }
        }
    }
}

fn passed_test_count(output: &str) -> usize {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("test result: ok. ")?;
            rest.split_once(" passed")?.0.parse::<usize>().ok()
        })
        .sum()
}

fn first_error(output: &str) -> Option<String> {
    output
        .lines()
        .find(|line| line.trim_start().starts_with("error"))
        .map(str::to_owned)
}

/// At most `bytes` of `text` from its first line that starts with `error`,
/// or its tail when no line does.
fn error_excerpt(text: &str, bytes: usize) -> &str {
    let start = text
        .match_indices("error")
        .map(|(i, _)| i)
        .find(|&i| i == 0 || text.as_bytes()[i - 1] == b'\n');
    match start {
        Some(i) => {
            let rest = &text[i..];
            let mut end = rest.len().min(bytes);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            &rest[..end]
        }
        None => tail(text, bytes),
    }
}

fn tail(text: &str, bytes: usize) -> &str {
    if text.len() <= bytes {
        text
    } else {
        let mut start = text.len() - bytes;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        &text[start..]
    }
}

#[cfg(test)]
mod tests {
    use super::{baseline, classify, error_excerpt, expand, passed_test_count, Worker};
    use crate::model::{Campaign, Mutant, OracleKind, OracleSpec, Outcome};
    use std::path::PathBuf;

    fn mutant(kind: OracleKind) -> Mutant {
        Mutant {
            id: "M".into(),
            campaign: Campaign::Exec,
            operator: "test".into(),
            package: "p".into(),
            file: PathBuf::from("src/lib.rs"),
            function: None,
            start: 0,
            end: 1,
            original: "a".into(),
            replacement: "b".into(),
            expected_occurrences: 1,
            detail: None,
            oracle: OracleSpec {
                kind,
                package: None,
                command: Vec::new(),
                expected_pattern: None,
                invalid_pattern: None,
                required_test_count: None,
            },
        }
    }

    #[test]
    fn proof_failures_are_kills_but_compile_failures_are_invalid() {
        let proof = classify(
            &mutant(OracleKind::Verus),
            Some(101),
            false,
            "error: postcondition not satisfied",
        );
        assert_eq!(proof.0, Outcome::KilledByProof);
        let test = classify(
            &mutant(OracleKind::Verus),
            Some(101),
            false,
            "test result: FAILED. 1 passed; 1 failed",
        );
        assert_eq!(test.0, Outcome::KilledByTest);
        let compile = classify(
            &mutant(OracleKind::Verus),
            Some(101),
            false,
            "error[E0308]: mismatched types",
        );
        assert_eq!(compile.0, Outcome::Invalid);
    }

    #[test]
    fn arithmetic_and_requires_diagnostics_are_proof_kills() {
        for text in [
            "error: possible division by zero\n --> src/lib.rs:5:9",
            "error: requires not satisfied\n --> src/lib.rs:5:9",
            "error: possible arithmetic underflow/overflow",
            "error: possible array index out of bounds",
        ] {
            let result = classify(&mutant(OracleKind::Verus), Some(101), false, text);
            assert_eq!(result.0, Outcome::KilledByProof, "{text}");
        }
        // An unrecognized diagnostic is still a kill once the verification
        // summary reports errors, because type checking already succeeded.
        let result = classify(
            &mutant(OracleKind::Verus),
            Some(101),
            false,
            "error: some future diagnostic\nverification results:: 3 verified, 1 errors",
        );
        assert_eq!(result.0, Outcome::KilledByProof);
        let result = classify(
            &mutant(OracleKind::Verus),
            Some(101),
            false,
            "error[E0425]: cannot find value `g` in this scope",
        );
        assert_eq!(result.0, Outcome::Invalid);
    }

    /// `cargo verus build` prints one summary per verified crate, dependencies
    /// first. A failure in a later crate is still a proof kill, not an invalid
    /// mutant because cargo also says `could not compile`.
    #[test]
    fn a_later_failing_summary_line_is_a_proof_kill() {
        let output = "verification results:: 2045 verified, 0 errors\n\
                      error: some future diagnostic\n\
                      verification results:: 3 verified, 1 errors\n\
                      error: could not compile `app` (lib) due to 1 previous error";
        let result = classify(&mutant(OracleKind::Verus), Some(101), false, output);
        assert_eq!(result.0, Outcome::KilledByProof);
    }

    #[test]
    fn source_and_target_placeholders_bind_to_the_worker_sandbox() {
        let template: Vec<String> = ["docker", "-v", "{source}:{source}", "-e", "T={target}"]
            .map(String::from)
            .to_vec();
        let bound = expand(
            &template,
            &mutant(OracleKind::Verus),
            Worker {
                source: std::path::Path::new("/w/source"),
                target: std::path::Path::new("/w/target"),
                index: 0,
            },
        );
        assert_eq!(
            bound,
            ["docker", "-v", "/w/source:/w/source", "-e", "T=/w/target"]
        );
    }

    #[test]
    fn command_placeholders_expand_per_mutant_and_worker() {
        let template: Vec<String> = [
            "env",
            "VOL=target-{worker}",
            "verify",
            "-p",
            "{package}",
            "--verify-module",
            "{module}",
            "--fn={function}",
            "{id}",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let mut m = mutant(OracleKind::Verus);
        m.package = "my-crate".into();
        m.id = "selected-{worker}-{target}".into();
        m.function = Some("run-{target}".into());
        for (file, module) in [
            ("crates/x/src/mgr_rc.rs", "mgr_rc"),
            ("crates/x/src/a/b.rs", "a::b"),
            ("crates/x/src/a/b/mod.rs", "a::b"),
            ("crates/x/src/lib.rs", "my_crate"),
        ] {
            m.file = PathBuf::from(file);
            let command = expand(
                &template,
                &m,
                Worker {
                    index: 3,
                    source: std::path::Path::new("."),
                    target: std::path::Path::new("target"),
                },
            );
            assert_eq!(
                command,
                [
                    "env",
                    "VOL=target-3",
                    "verify",
                    "-p",
                    "my-crate",
                    "--verify-module",
                    module,
                    "--fn=run-{target}",
                    "selected-{worker}-{target}"
                ],
                "{file}"
            );
        }
    }

    #[test]
    fn test_count_sums_across_cargo_targets() {
        let output = "test result: ok. 1 passed; 0 failed\n\
                      test result: ok. 0 passed; 0 failed\n";
        assert_eq!(passed_test_count(output), 1);
    }

    fn redundancy_fixture() -> (Mutant, crate::config::VerificationConfig) {
        let verification = crate::config::VerificationConfig {
            // Verifies every package except `bad`.
            command: vec![
                "sh".into(),
                "-c".into(),
                "if [ {package} = bad ]; then echo 'error: postcondition not satisfied'; exit 1; fi; \
                 echo 'verification results:: 1 verified, 0 errors'"
                    .into(),
            ],
            ..crate::config::VerificationConfig::default()
        };
        (mutant(OracleKind::Verus), verification)
    }

    #[test]
    fn redundancy_survives_only_if_every_package_verifies() {
        let (mutant, verification) = redundancy_fixture();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let all = ["a".to_string(), "b".to_string()];
        let (execution, ran) =
            super::execute_redundancy(dir.path(), &target, &mutant, &verification, 0, &all)
                .unwrap();
        assert_eq!(execution.outcome, Outcome::Redundant);
        assert_eq!(ran, all);
        let breaking = ["a".to_string(), "bad".to_string(), "never".to_string()];
        let (execution, ran) =
            super::execute_redundancy(dir.path(), &target, &mutant, &verification, 0, &breaking)
                .unwrap();
        assert_eq!(execution.outcome, Outcome::KilledByProof);
        assert_eq!(ran, ["a", "bad"], "stops at the first failing package");
    }

    #[test]
    fn a_failing_baseline_keeps_its_whole_output_and_quotes_the_first_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("baseline.log");
        // Errors first, then more notes than the quoted excerpt holds.
        let script = "echo 'warning: unused'; echo 'error: assertion failed'; \
                      echo ' --> src/lib.rs:3:5'; i=0; while [ $i -lt 600 ]; do \
                      echo 'note: automatically chose triggers'; i=$((i+1)); done; exit 101";
        let command = ["sh", "-c", script].map(String::from);
        let err = baseline(
            dir.path(),
            &dir.path().join("target"),
            &command,
            60,
            &OracleKind::Verus,
            None,
            &log,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("error: assertion failed\n --> src/lib.rs:3:5"),
            "{err}"
        );
        assert!(
            err.contains(&format!("full output: {}", log.display())),
            "{err}"
        );
        let saved = std::fs::read_to_string(&log).unwrap();
        assert!(saved.starts_with("warning: unused\nerror: assertion failed\n"));
        assert_eq!(
            saved.matches("note: automatically chose triggers").count(),
            600
        );

        // A passing baseline is logged too.
        let ok = [
            "sh",
            "-c",
            "echo 'verification results:: 3 verified, 0 errors'",
        ]
        .map(String::from);
        baseline(
            dir.path(),
            &dir.path().join("target"),
            &ok,
            60,
            &OracleKind::Verus,
            None,
            &log,
        )
        .unwrap();
        assert!(std::fs::read_to_string(&log)
            .unwrap()
            .contains("3 verified"));
    }

    #[test]
    fn the_excerpt_starts_at_an_error_line_or_falls_back_to_the_tail() {
        assert_eq!(
            error_excerpt("note: a\nerror: b\nnote: c\n", 100),
            "error: b\nnote: c\n"
        );
        assert_eq!(error_excerpt("an error inside a line\nlast", 4), "last");
        assert_eq!(error_excerpt("error: ééé", 9), "error: é");
    }
}
