//! `neyuki update`: `keygen` keeps private keys out of projects, `build`
//! embeds `[app.update]`, and `manifest` writes a manifest whose signatures
//! verify with the key the apps were built with, and refuses to sign with
//! any other.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use neyuki::app::updater;

fn neyuki() -> Command {
    Command::new(env!("CARGO_BIN_EXE_neyuki"))
}

fn scratch(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("neyuki-update-cli-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn ok(output: Output, what: &str) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{} failed:\n--- stdout ---\n{}--- stderr ---\n{}",
        what,
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

fn fails(output: Output, needle: &str, what: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{} should fail", what);
    assert!(stderr.contains(needle), "{}: {}", what, stderr);
}

/// Makes a key with `keygen` and returns its file and public key.
fn keygen(dir: &Path, name: &str) -> (PathBuf, String) {
    let key = dir.join("keys").join(name);
    let out = ok(
        neyuki()
            .args(["update", "keygen", "--out"])
            .arg(&key)
            .output()
            .expect("run keygen"),
        "keygen",
    );
    let pubkey = out
        .lines()
        .find_map(|line| line.strip_prefix("pubkey = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("keygen prints the public key")
        .to_string();
    (key, pubkey)
}

fn write_project(dir: &Path, version: &str, update: &str) {
    std::fs::create_dir_all(dir).expect("create project");
    std::fs::write(
        dir.join("neyuki.toml"),
        format!(
            "[package]\nname = \"updater-test\"\nversion = \"{version}\"\n\n\
             [app]\nname = \"Updater Test\"\nidentifier = \"test.neyuki.updater\"\n\n{update}"
        ),
    )
    .expect("write neyuki.toml");
    std::fs::write(dir.join("main.nyk"), "print(\"hi\")\n").expect("write main.nyk");
}

fn build(project: &Path, out: &Path) -> Output {
    neyuki()
        .args(["build", "--no-runtime", "-o"])
        .arg(out)
        .arg(project)
        .output()
        .expect("run build")
}

#[test]
fn keygen_keeps_keys_private() {
    let dir = scratch("keygen");
    let (key, pubkey) = keygen(&dir, "update.key");
    assert!(updater::parse_public_key(&pubkey).is_ok(), "{}", pubkey);
    let pem = std::fs::read_to_string(&key).expect("read the key");
    let private = updater::parse_private_key(&pem).expect("a PKCS#8 Ed25519 key");
    assert_eq!(
        updater::public_key_text(&private.verifying_key()),
        pubkey,
        "the printed public key is the key's"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key)
            .expect("stat the key")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "only the owner can read the key");
    }
    // `pubkey` prints it again.
    let printed = ok(
        neyuki()
            .args(["update", "pubkey", "--key"])
            .arg(&key)
            .output()
            .expect("run pubkey"),
        "pubkey",
    );
    assert_eq!(printed.trim(), pubkey);

    // An existing key is not replaced without --force.
    fails(
        neyuki()
            .args(["update", "keygen", "--out"])
            .arg(&key)
            .output()
            .expect("run keygen"),
        "already exists",
        "overwriting a key",
    );
    assert_eq!(std::fs::read_to_string(&key).expect("read the key"), pem);

    // The private key never goes into a project or repository.
    let project = dir.join("project");
    write_project(&project, "1.0.0", "");
    for inside in [
        project.join("update.key"),
        project.join("sub").join("k.key"),
    ] {
        fails(
            neyuki()
                .args(["update", "keygen", "--out"])
                .arg(&inside)
                .output()
                .expect("run keygen"),
            "refusing to write a private key",
            "a key inside a project",
        );
        assert!(!inside.exists());
    }

    // Neither does it go there through a link.
    #[cfg(unix)]
    {
        let link = dir.join("link");
        std::os::unix::fs::symlink(&project, &link).expect("link to the project");
        fails(
            neyuki()
                .args(["update", "keygen", "--out"])
                .arg(link.join("k.key"))
                .output()
                .expect("run keygen"),
            "refusing to write a private key",
            "a key inside a linked project",
        );
    }

    // --force replaces the key, and leaves nothing else behind.
    let forced = ok(
        neyuki()
            .args(["update", "keygen", "--force", "--out"])
            .arg(&key)
            .output()
            .expect("run keygen"),
        "keygen --force",
    );
    assert!(!forced.contains(&pubkey), "a new key: {}", forced);
    assert!(!forced.contains("PRIVATE KEY"), "{}", forced);
    assert_ne!(std::fs::read_to_string(&key).expect("read the key"), pem);
    assert_eq!(
        std::fs::read_dir(dir.join("keys")).expect("list").count(),
        1
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn build_refuses_to_bundle_the_private_key() {
    let dir = scratch("bundled-key");
    let (key, pubkey) = keygen(&dir, "update.key");
    let (other, _) = keygen(&dir, "other.key");
    let project = dir.join("project");
    write_project(
        &project,
        "1.0.0",
        &format!(
            "[app.update]\nurl = \"https://example.com/latest.json\"\npubkey = \"{pubkey}\"\n"
        ),
    );
    let assets = project.join("assets");
    std::fs::create_dir_all(&assets).expect("create assets");
    // Someone else's key may be an asset; this app's may not, wherever in
    // a file it is.
    std::fs::copy(&other, assets.join("test.pem")).expect("copy a key");
    ok(build(&project, &dir.join("out").join("app")), "another key");
    let pem = std::fs::read_to_string(&key).expect("read the key");
    std::fs::write(assets.join("notes.txt"), format!("secret:\n{pem}\n")).expect("write");
    fails(
        build(&project, &dir.join("leak").join("app")),
        "contains the private key of [app.update]",
        "bundling the update key",
    );
    assert!(!dir.join("leak").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn build_checks_app_update() {
    let dir = scratch("build");
    let (_, pubkey) = keygen(&dir, "update.key");
    let project = dir.join("project");
    for (update, needle) in [
        (
            "[app.update]\nurl = \"https://example.com/latest.json\"\n".to_string(),
            "needs both",
        ),
        (
            format!(
                "[app.update]\nurl = \"http://example.com/latest.json\"\npubkey = \"{pubkey}\"\n"
            ),
            "https://",
        ),
        (
            "[app.update]\nurl = \"https://example.com/latest.json\"\npubkey = \"bm90IGEga2V5\"\n"
                .to_string(),
            "pubkey",
        ),
    ] {
        write_project(&project, "1.0.0", &update);
        fails(
            build(&project, &dir.join("out").join("app")),
            needle,
            &update,
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn manifest_signs_built_apps() {
    let dir = scratch("manifest");
    let (key, pubkey) = keygen(&dir, "update.key");
    let project = dir.join("project");
    write_project(
        &project,
        "1.1.0",
        &format!(
            "[app.update]\nurl = \"https://example.com/notes/latest.json\"\npubkey = \"{pubkey}\"\n"
        ),
    );
    ok(build(&project, &dir.join("v2").join("app")), "build 1.1.0");
    let nykpak = dir.join("v2").join("app.nykpak");

    let site = dir.join("site");
    let out = ok(
        neyuki()
            .args(["update", "manifest", "--key"])
            .arg(&key)
            .args(["--base-url", "https://example.com/notes/1.1.0"])
            .args(["--notes", "Second release."])
            .arg("-o")
            .arg(site.join("latest.json"))
            .arg(&nykpak)
            .output()
            .expect("run manifest"),
        "update manifest",
    );
    assert!(
        out.contains("app.nykpak -> https://example.com/notes/1.1.0/app.nykpak"),
        "{}",
        out
    );
    let text = std::fs::read(site.join("latest.json")).expect("read the manifest");
    let manifest: serde_json::Value = serde_json::from_slice(&text).expect("the manifest is JSON");
    assert_eq!(manifest["format"], 1);
    assert_eq!(manifest["app"], "test.neyuki.updater");
    assert_eq!(manifest["version"], "1.1.0");
    assert_eq!(manifest["notes"], "Second release.");
    let entry = &manifest["targets"]["nykpak"];
    assert_eq!(entry["url"], "https://example.com/notes/1.1.0/app.nykpak");
    let bytes = std::fs::read(&nykpak).expect("read the build");
    assert_eq!(entry["size"], bytes.len() as u64);
    assert_eq!(entry["sha256"], updater::sha256_hex(&bytes).as_str());

    // The signature verifies with the app's key, and binds what it signs.
    let release = updater::parse_manifest(&text, updater::PORTABLE_TARGET)
        .expect("a valid manifest")
        .expect("an entry for nykpak");
    let public = updater::parse_public_key(&pubkey).expect("the public key");
    updater::verify(&public, &release).expect("the signature verifies");
    let mut relabelled = release.clone();
    relabelled.version = "9.0.0".to_string();
    assert!(updater::verify(&public, &relabelled).is_err());

    // A target can be named, and an artifact without app metadata needs
    // --version and --app.
    let plain = dir.join("plain-binary");
    std::fs::write(&plain, b"not an app").expect("write a file");
    fails(
        neyuki()
            .args(["update", "manifest", "--key"])
            .arg(&key)
            .args(["--base-url", "https://example.com/"])
            .arg("-o")
            .arg(dir.join("plain.json"))
            .arg(format!("{}=x86_64-linux", plain.display()))
            .output()
            .expect("run manifest"),
        "pass --version",
        "an artifact without metadata",
    );
    ok(
        neyuki()
            .args(["update", "manifest", "--key"])
            .arg(&key)
            .args(["--base-url", "https://example.com/"])
            .args(["--version", "2.0.0", "--app", "test.neyuki.plain"])
            .arg("-o")
            .arg(dir.join("plain.json"))
            .arg(format!("{}=x86_64-linux", plain.display()))
            .output()
            .expect("run manifest"),
        "manifest with --version and --app",
    );
    let plain_text = std::fs::read(dir.join("plain.json")).expect("read the manifest");
    let plain_release = updater::parse_manifest(&plain_text, "x86_64-linux")
        .expect("a valid manifest")
        .expect("an entry for x86_64-linux");
    assert_eq!(plain_release.app, "test.neyuki.plain");
    updater::verify(&public, &plain_release).expect("the signature verifies");

    // Another key cannot sign for apps built with this one, a version that
    // contradicts the build is refused, and the base URL must be HTTPS.
    let (other, _) = keygen(&dir, "other.key");
    let manifest_with = |key: &Path, extra: &[&str], base: &str| {
        neyuki()
            .args(["update", "manifest", "--key"])
            .arg(key)
            .args(["--base-url", base])
            .args(extra)
            .arg("-o")
            .arg(dir.join("wrong.json"))
            .arg(&nykpak)
            .output()
            .expect("run manifest")
    };
    fails(
        manifest_with(&other, &[], "https://example.com/"),
        "another update key",
        "signing with another key",
    );
    fails(
        manifest_with(&key, &["--version", "1.2.0"], "https://example.com/"),
        "does not match",
        "a version that contradicts the build",
    );
    fails(
        manifest_with(&key, &[], "http://example.com/"),
        "https://",
        "a plain http base URL",
    );
    assert!(!dir.join("wrong.json").exists());
    // Unless the release is there to change the key.
    ok(
        manifest_with(&other, &["--allow-key-change"], "https://example.com/"),
        "changing the key",
    );
    let _ = std::fs::remove_dir_all(&dir);
}
