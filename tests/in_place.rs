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
