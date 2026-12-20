//! Bootstraps the self-hosted compiler in `bootstrap/` and checks that it
//! compiles itself exactly like the Rust compiler does.
//!
//! - Stage 1: `neyuki compile` (the Rust compiler) compiles every `.nyk`
//!   file under `bootstrap/` into `stage1/`. `stage1/compiler.nykb` is the
//!   self-hosted compiler as bytecode.
//! - Stage 2: `stage1/compiler.nykb` compiles the same files into `stage2/`.
//!   `stage2/compiler.nykb` is `compiler_stage2.nykb` from the roadmap.
//!
//! Every Stage 2 file must equal its Stage 1 file byte for byte. Both stages
//! run from `bootstrap/` with the same relative paths, because the source path
//! ends up in the bytecode as the chunk name. `stage1/` holds no `.nyk` files,
//! so the compiler's `require`s load the Stage 1 bytecode (the entry script's
//! directory is searched first).
//!
//! It also runs the Neyuki tests in `bootstrap/tests/`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

fn neyuki() -> Command {
    Command::new(env!("CARGO_BIN_EXE_neyuki"))
}

fn bootstrap_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("bootstrap")
}

/// Every `.nyk` file under `dir`, relative to it, with `/` separators.
fn sources(dir: &Path, prefix: &str, out: &mut Vec<String>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|e| e.expect("directory entry"))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if path.is_dir() {
            sources(&path, &format!("{prefix}{name}/"), out);
        } else if name.ends_with(".nyk") {
            out.push(format!("{prefix}{name}"));
        }
    }
}

/// Runs `cmd` from `bootstrap/` and panics with its output if it fails.
fn run(mut cmd: Command, what: &str) {
    let out = cmd
        .current_dir(bootstrap_dir())
        .output()
        .unwrap_or_else(|e| panic!("{what}: cannot run neyuki: {e}"));
    assert!(
        out.status.success(),
        "{what} failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Calls `f` on every item, spread over the available cores.
fn parallel<T: Sync>(items: &[T], f: impl Fn(&T) + Sync) {
    let next = Mutex::new(0usize);
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads.min(items.len()) {
            s.spawn(|| {
                loop {
                    let i = {
                        let mut next = next.lock().unwrap();
                        let i = *next;
                        *next += 1;
                        i
                    };
                    let Some(item) = items.get(i) else { break };
                    f(item);
                }
            });
        }
    });
}

#[test]
fn stage2_equals_stage1() {
    let mut files = Vec::new();
    sources(&bootstrap_dir(), "", &mut files);
    assert!(
        files.iter().any(|f| f == "compiler.nyk"),
        "bootstrap/compiler.nyk is missing"
    );

    let work = std::env::temp_dir().join(format!("neyuki-bootstrap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let stage1 = work.join("stage1");
    let stage2 = work.join("stage2");
    for file in &files {
        for stage in [&stage1, &stage2] {
            let parent = stage.join(file);
            std::fs::create_dir_all(parent.parent().unwrap()).unwrap();
        }
    }
    let output = |stage: &Path, file: &str| stage.join(format!("{file}b"));

    parallel(&files, |file| {
        let mut cmd = neyuki();
        cmd.arg("compile").arg(file).arg(output(&stage1, file));
        run(cmd, &format!("stage 1 ({file})"));
    });

    let compiler = output(&stage1, "compiler.nyk");
    parallel(&files, |file| {
        let mut cmd = neyuki();
        cmd.arg(&compiler).arg(file).arg(output(&stage2, file));
        run(cmd, &format!("stage 2 ({file})"));
    });

    let differ: Vec<&String> = files
        .iter()
        .filter(|file| {
            let a = std::fs::read(output(&stage1, file)).unwrap();
            let b = std::fs::read(output(&stage2, file)).unwrap();
            a != b
        })
        .collect();
    assert!(
        differ.is_empty(),
        "stage 2 bytecode differs from stage 1 for: {differ:?} (outputs kept in {})",
        work.display()
    );
    let _ = std::fs::remove_dir_all(&work);
}

/// The Neyuki tests in `bootstrap/tests/` (lexer, parser and compiler).
#[test]
fn bootstrap_tests_pass() {
    let mut cmd = neyuki();
    cmd.arg("test");
    run(cmd, "neyuki test in bootstrap/");
}
