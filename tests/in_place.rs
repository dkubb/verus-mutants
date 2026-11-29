//! Exercise the in-place CLI with a controlled verifier.
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const ORIGINAL: &str =
    "// uncommitted edit\nverus! { fn both(a: bool, b: bool) -> bool { a && b } }\n";
const BACKUP: &str = "target/verus-mutants/in-place-original.json";

fn project(when_mutated: &str) -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let dir = project.path();
    fs::create_dir(dir.join("src")).unwrap();
    fs::write(dir.join("src/lib.rs"), ORIGINAL).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\nedition = '2021'\n",
    )
    .unwrap();
    let oracle = format!(
        "set -eu\nif grep -q 'a && b' src/lib.rs; then echo 'verification results:: 1 verified, 0 errors'; exit 0; fi\ntest -f {BACKUP}\n{when_mutated}"
    );
    fs::write(
        dir.join(".verus-mutants.toml"),
        format!("[verification]\ncommand = ['sh', '-c', {oracle:?}]\n"),
    )
    .unwrap();
    project
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
        .current_dir(dir)
        .args(["run", "--in-place", "--limit", "1", "--json"])
        .args(args)
        .output()
        .unwrap()
}

fn expect_error(output: Output, reason: &str) {
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        !output.status.success() && stderr.contains(reason),
        "{stderr}"
    );
}

#[test]
fn restores_the_original_after_a_proof_kill() {
    let project = project("echo 'error: postcondition not satisfied'; exit 1");
    let output = run(project.path(), &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(summary["results"][0]["outcome"], "killed-by-proof");
    assert_eq!(
        fs::read_to_string(project.path().join("src/lib.rs")).unwrap(),
        ORIGINAL
    );
    assert!(!project.path().join(BACKUP).exists());
}

#[test]
fn preserves_a_competing_edit_and_blocks_restart() {
    let project = project(
        "echo 'newer edit' > src/lib.rs; echo 'verification results:: 1 verified, 0 errors'",
    );
    let dir = project.path();
    expect_error(run(dir, &[]), "source changed during mutation");
    assert_eq!(
        fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        "newer edit\n"
    );
    let backup: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join(BACKUP)).unwrap()).unwrap();
    assert_eq!(backup["original"], ORIGINAL);
    assert_eq!(backup["file"], "src/lib.rs");
    expect_error(run(dir, &[]), "previous mutation backup");
}

#[test]
fn refuses_competing_workers() {
    let project = project("exit 1");
    let dir = project.path();
    expect_error(run(dir, &["--jobs", "2"]), "--in-place requires --jobs 1");
    fs::create_dir_all(dir.join("target/verus-mutants")).unwrap();
    let lock = fs::File::create(dir.join("target/verus-mutants/in-place.lock")).unwrap();
    lock.try_lock().unwrap();
    expect_error(run(dir, &[]), "locking checkout");
    assert_eq!(
        fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        ORIGINAL
    );
}

#[test]
fn rejects_a_build_directory_in_the_source_tree() {
    let project = project("exit 1");
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
        .current_dir(project.path())
        .env(
            "CARGO_TARGET_DIR",
            project.path().canonicalize().unwrap().join("local-build"),
        )
        .args(["run", "--in-place"])
        .output()
        .unwrap();
    expect_error(output, "outside the checkout");
}

#[test]
#[cfg(unix)]
fn refuses_to_mutate_a_symlinked_source() {
    use std::io::Write;
    let project = project("exit 1");
    let dir = project.path();
    std::os::unix::fs::symlink("lib.rs", dir.join("src/alias.rs")).unwrap();
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(dir.join(".verus-mutants.toml"))
        .unwrap();
    writeln!(
        config,
        "[[manual_mutant]]\nid='alias'\nfile='src/alias.rs'\nreplace='a && b'\nwith='a'"
    )
    .unwrap();
    expect_error(
        run(dir, &["--manual-only"]),
        "in-place mutation requires a regular checkout path",
    );
    assert_eq!(
        fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
        ORIGINAL
    );
}

fn configured(manifest: &Path, config: &Path, action: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
        .arg(action)
        .arg("--manifest-path")
        .arg(manifest)
        .arg("--config")
        .arg(config)
        .arg("--json")
        .output()
        .unwrap()
}

#[test]
fn reports_a_missing_external_configuration() {
    let project = project("exit 1");
    let missing = project.path().join("absent.toml");
    expect_error(
        configured(project.path(), &missing, "list"),
        missing.to_str().unwrap(),
    );
}

#[test]
fn reports_a_missing_workspace_path() {
    let project = project("exit 1");
    let missing = project.path().join("absent-workspace");
    let config = project.path().join(".verus-mutants.toml");
    expect_error(
        configured(&missing, &config, "list"),
        missing.to_str().unwrap(),
    );
}

#[test]
fn rejects_two_explicit_configuration_paths() {
    let project = project("exit 1");
    let manifest = project.path().join(".verus-mutants.toml");
    let config = project.path().join("other.toml");
    fs::write(&config, "").unwrap();
    expect_error(
        configured(&manifest, &config, "list"),
        "--config requires a workspace directory or Cargo.toml",
    );
}

#[test]
fn reads_a_separate_config_against_the_selected_workspace() {
    let project = project("exit 1");
    let configs = tempfile::tempdir().unwrap();
    let config = configs.path().join("probe.toml");
    fs::write(
        project.path().join(".verus-mutants.toml"),
        "[project]\nexclude_functions = ['both']\n",
    )
    .unwrap();
    fs::write(&config, "[verification]\nbaseline_command=['sh','-c','echo \"verification results:: 1 verified, 0 errors\"']\ncommand=['sh','-c','echo \"error: postcondition not satisfied\"; exit 1']").unwrap();
    let list = configured(project.path(), &config, "list");
    assert!(list.status.success());
    let inventory: Vec<serde_json::Value> = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(inventory.len(), 2);

    let results = configured(&project.path().join("Cargo.toml"), &config, "run");
    assert!(
        results.status.success(),
        "{}",
        String::from_utf8_lossy(&results.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&results.stdout).unwrap();
    assert_eq!(report["results"].as_array().unwrap().len(), 2);
    assert!(report["results"]
        .as_array()
        .unwrap()
        .iter()
        .all(|row| row["outcome"] == "killed-by-proof"));
}

#[test]
fn passes_the_listed_id_to_the_mutant_oracle() {
    let project = project("exit 1");
    let dir = project.path();
    fs::write(dir.join(".verus-mutants.toml"), r#"
[verification]
baseline_command = ['sh', '-c', 'echo "verification results:: 1 verified, 0 errors"']
command = ['sh', '-c', 'echo "$1" > received-id; echo "error: postcondition not satisfied"; exit 1', 'oracle', '{id}']
"#).unwrap();
    let listed = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
        .current_dir(dir)
        .args(["list", "--json"])
        .output()
        .unwrap();
    assert!(listed.status.success());
    let inventory: Vec<serde_json::Value> = serde_json::from_slice(&listed.stdout).unwrap();
    let id = inventory[0]["id"].as_str().unwrap();
    let output = run(dir, &["--mutant", id]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["results"].as_array().unwrap().len(), 1);
    assert_eq!(report["results"][0]["mutant"]["id"], id);
    assert_eq!(
        fs::read_to_string(dir.join("received-id")).unwrap().trim(),
        id
    );
}

const RUST_ONLY: &str = "pub fn positive(x: i32) -> bool { x > 0 }";

fn rust_only_project() -> tempfile::TempDir {
    let fixture = project("exit 1");
    fs::write(fixture.path().join("src/lib.rs"), RUST_ONLY).unwrap();
    fixture
}

fn list_workspace(dir: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
        .args(["list", "--json"])
        .current_dir(dir)
        .output()
        .unwrap()
}

#[test]
fn requires_enabling_rust_mutation_for_an_unverified_workspace() {
    let fixture = rust_only_project();
    expect_error(
        list_workspace(fixture.path()),
        "found no Verus workspace packages",
    );
}

#[test]
fn lists_enabled_rust_mutants_in_a_workspace_without_verus() {
    let project = rust_only_project();
    let dir = project.path();
    let rust = RUST_ONLY;
    let column = rust.rfind('>').unwrap() + 1;
    let entry = serde_json::json!([{
        "file":"src/lib.rs", "function":{"function_name":"positive"},
        "genre":"BinaryOperator", "name":"change positive threshold", "package":"fixture",
        "replacement":">=", "span":{"start":{"line":1,"column":column},"end":{"line":1,"column":column+1}}
    }]);
    fs::write(dir.join("inventory.json"), entry.to_string()).unwrap();
    fs::write(
        dir.join(".verus-mutants.toml"),
        r#"
[rust_mutants]
enabled = true
inventory_command = ['cat', 'inventory.json']
[rust_mutants.oracle]
kind = 'command'
command = ['sh', '-c', 'grep -q "x >= 0" src/lib.rs && touch received-mutant; exit 0']
"#,
    )
    .unwrap();
    let output = list_workspace(dir);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let inventory: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(inventory.len(), 1);
    assert_eq!(inventory[0]["campaign"], "rust");
    let isolated = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
        .current_dir(dir)
        .args(["run", "--json"])
        .output()
        .unwrap();
    let in_place = run(dir, &[]);
    for output in [isolated, in_place] {
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["results"].as_array().unwrap().len(), 1);
        assert_eq!(report["results"][0]["mutant"]["id"], inventory[0]["id"]);
        assert_eq!(report["results"][0]["outcome"], "survived");
        expect_error(output, "one or more mutants survived");
    }
    assert!(dir.join("received-mutant").is_file());
    assert_eq!(fs::read_to_string(dir.join("src/lib.rs")).unwrap(), rust);
    assert!(!dir.join(BACKUP).exists());
}

#[cfg(unix)]
mod lifecycle {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const PHASES: [&str; 4] = ["prepare", "applied", "restoring", "restored"];
    const CONCURRENT: &str = "newer editor contents\n";

    fn with_hook(
        reject: &str,
        edit_during: &str,
        oracle: &str,
    ) -> (tempfile::TempDir, Output, Vec<String>) {
        let project = project(oracle);
        let hook = project.path().join("hook");
        fs::write(
            &hook,
            r#"#!/bin/sh
set -eu
case "$1" in
    applied|restoring) if grep -q 'a && b' src/lib.rs; then exit 2; fi ;;
    prepare|restored) grep -q 'a && b' src/lib.rs ;;
    *) exit 2 ;;
esac
echo "$1 $2" >> phases
if [ "$1" = "$EDIT_DURING" ]; then echo 'newer editor contents' > src/lib.rs; fi
echo noise-on-stdout
case "|$REJECT|" in *"|$1|"*) exit 1 ;; esac
"#,
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
            .current_dir(project.path())
            .env("VERUS_MUTANTS_LIFECYCLE", hook)
            .env("REJECT", reject)
            .env("EDIT_DURING", edit_during)
            .args(["run", "--in-place", "--limit", "1", "--json"])
            .output()
            .unwrap();
        let calls = fs::read_to_string(project.path().join("phases")).unwrap();
        let mut id = None;
        let mut phases = Vec::new();
        for line in calls.lines() {
            let (phase, actual) = line.split_once(' ').unwrap();
            assert_eq!(*id.get_or_insert(actual), actual);
            phases.push(phase.to_owned());
        }
        (project, output, phases)
    }

    #[test]
    fn observes_both_writes_and_keeps_json_stdout() {
        let (project, output, phases) = with_hook(
            "",
            "",
            "touch verified; echo 'error: postcondition not satisfied'; exit 1",
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let summary: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(summary["results"][0]["outcome"], "killed-by-proof");
        assert_eq!(phases, PHASES);
        assert!(project.path().join("verified").exists());
        assert_eq!(
            fs::read_to_string(project.path().join("src/lib.rs")).unwrap(),
            ORIGINAL
        );
        assert!(!project.path().join(BACKUP).exists());
    }

    #[test]
    fn a_rejected_hook_stops_at_the_authorized_boundary() {
        for (reject, calls, ran, restored, backup) in [
            ("prepare", &PHASES[..1], false, true, false),
            ("applied", &PHASES[..], false, true, false),
            ("restoring", &PHASES[..3], true, false, true),
            ("restored", &PHASES[..], true, true, true),
        ] {
            let (project, output, phases) = with_hook(
                reject,
                "",
                "touch verified; echo 'error: postcondition not satisfied'; exit 1",
            );
            expect_error(output, &format!("{reject} lifecycle hook"));
            assert_eq!(phases, calls, "{reject}");
            let dir = project.path();
            assert_eq!(dir.join("verified").exists(), ran, "{reject}");
            assert_eq!(
                fs::read_to_string(dir.join("src/lib.rs")).unwrap() == ORIGINAL,
                restored,
                "{reject}"
            );
            assert_eq!(dir.join(BACKUP).exists(), backup, "{reject}");
        }
    }

    #[test]
    fn reports_both_rejected_application_and_restoration() {
        let (project, output, phases) = with_hook("applied|restoring", "", "touch verified");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            !output.status.success()
                && stderr.contains("applied lifecycle hook")
                && stderr.contains("restoring lifecycle hook"),
            "{stderr}"
        );
        assert_eq!(phases, PHASES[..3]);
        assert!(project.path().join(BACKUP).is_file());
        assert!(!project.path().join("verified").exists());
    }

    #[test]
    fn rejects_a_hook_in_an_isolated_campaign() {
        let project = project("exit 1");
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
            .env("VERUS_MUTANTS_LIFECYCLE", "unused")
            .current_dir(project.path())
            .arg("run")
            .output()
            .unwrap();
        expect_error(output, "requires --in-place");
    }

    #[test]
    fn competing_edits_before_or_during_hooks_survive() {
        for (during, calls, backed_up) in [
            ("prepare", &PHASES[..1], false),
            ("applied", &PHASES[..2], true),
            ("oracle", &PHASES[..2], true),
            ("restoring", &PHASES[..3], true),
            ("restored", &PHASES[..], true),
        ] {
            let oracle = if during == "oracle" {
                "echo 'newer editor contents' > src/lib.rs; echo 'verification results:: 1 verified, 0 errors'"
            } else {
                "echo 'verification results:: 1 verified, 0 errors'"
            };
            let (project, output, phases) = with_hook("", during, oracle);
            expect_error(output, "source changed during mutation");
            assert_eq!(phases, calls, "{during}");
            assert_eq!(
                fs::read_to_string(project.path().join("src/lib.rs")).unwrap(),
                CONCURRENT,
                "{during}"
            );
            assert_eq!(project.path().join(BACKUP).exists(), backed_up, "{during}");
        }
    }

    #[test]
    fn a_stalled_prepare_times_out_before_the_source_is_touched() {
        use std::io::Write;
        let fixture = project("exit 1");
        let dir = fixture.path();
        let mut config = fs::OpenOptions::new()
            .append(true)
            .open(dir.join(".verus-mutants.toml"))
            .unwrap();
        writeln!(config, "timeout_seconds = 1").unwrap();
        drop(config);
        let hook = dir.join("hook");
        fs::write(&hook, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
            .current_dir(dir)
            .env("VERUS_MUTANTS_LIFECYCLE", hook)
            .args(["run", "--in-place", "--limit", "1", "--json"])
            .output()
            .unwrap();
        expect_error(output, "timed out");
        assert_eq!(
            fs::read_to_string(dir.join("src/lib.rs")).unwrap(),
            ORIGINAL
        );
        assert!(!dir.join(BACKUP).exists());
    }

    #[test]
    fn requires_an_existing_absolute_hook() {
        let project = project("exit 1");
        let inert = project.path().join("inert");
        fs::write(&inert, "").unwrap();
        fs::set_permissions(&inert, fs::Permissions::from_mode(0o644)).unwrap();
        for (hook, reason) in [
            (inert, "no executable permissions"),
            (project.path().to_owned(), "not a regular file"),
            (Path::new("").to_path_buf(), "absolute path"),
            (Path::new("relative-hook").to_path_buf(), "absolute path"),
            (project.path().join("missing-hook"), "not a regular file"),
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
                .current_dir(project.path())
                .env("VERUS_MUTANTS_LIFECYCLE", hook)
                .args(["run", "--in-place", "--limit", "1"])
                .output()
                .unwrap();
            expect_error(output, reason);
            assert!(!project.path().join(BACKUP).exists());
        }
    }
}

#[test]
#[cfg(unix)]
fn interruption_stops_an_oracle_descendant_that_ignores_term() {
    use std::process::Stdio;
    use std::thread;
    use std::time::{Duration, Instant};
    let project =
        project("trap 'sleep 0.25; touch target/forwarded; exit 0' TERM; (trap '' TERM INT; echo ready > target/ready; sleep 1; touch target/late) & wait");
    let dir = project.path();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cargo-verus-mutants"))
        .current_dir(dir)
        .args(["run", "--in-place", "--limit", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !dir.join("target/ready").exists() {
        if started.elapsed() >= Duration::from_secs(120) {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            let status = child.wait().unwrap();
            panic!("oracle failed to report readiness before interruption: {status}");
        }
        assert!(child.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(10));
    }
    let signal = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(signal.success());
    assert_eq!(child.wait().unwrap().code(), Some(130));
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    assert!(dir.join("target/forwarded").is_file());
    thread::sleep(Duration::from_millis(1200));
    assert!(
        !dir.join("target/late").exists(),
        "descendant wrote after interruption completed"
    );
    assert!(dir.join(BACKUP).is_file());
}
