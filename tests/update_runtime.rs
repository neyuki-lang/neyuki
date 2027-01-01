//! `@neyuki/update` over HTTP, against a server on a thread of this test
//! process: the scripts block on `try(update.check, ...)` in their main chunk
//! (where a `try` body cannot yield), which a server running in the same
//! interpreter could never answer.
//!
//! - checking and downloading a good update, and refusing a bad hash, a
//!   bad signature, another key, another app and an older version;
//! - a download that suspends only the task that called it, one that stalls,
//!   and one that is given up;
//! - redirects, which must be allowed by the sandbox like the first URL;
//! - end to end: a key pair from `neyuki update keygen`, two builds of one
//!   app, a manifest from `neyuki update manifest`, and the old build
//!   updating itself to the new one and restarting into it, as an executable
//!   and as a `--no-runtime` app with restricted permissions.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use neyuki::app::updater;

fn neyuki() -> Command {
    Command::new(env!("CARGO_BIN_EXE_neyuki"))
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "neyuki-update-runtime-{}-{}",
        name,
        std::process::id()
    ));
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

/// Serves the files under `root` on `port` until the test process ends,
/// reading each one when it is requested, so a script can change what is
/// published by writing files. A path under `/slow/` is answered after
/// 300 ms, one under `/stall/` stops halfway, and `/to?<url>` redirects.
fn serve(root: PathBuf, port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind the test server");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let root = root.clone();
            std::thread::spawn(move || answer(stream, &root));
        }
    });
}

fn answer(mut stream: TcpStream, root: &Path) {
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut request = String::new();
    if reader.read_line(&mut request).is_err() {
        return;
    }
    // Skip the headers.
    let mut line = String::new();
    while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
        line.clear();
    }
    let mut path = request.split_whitespace().nth(1).unwrap_or("/");
    if let Some(location) = path.strip_prefix("/to?") {
        let _ = write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        return;
    }
    if let Some(rest) = path.strip_prefix("/slow") {
        std::thread::sleep(Duration::from_millis(300));
        path = rest;
    }
    let stall = path.strip_prefix("/stall");
    let file = root.join(stall.unwrap_or(path).trim_start_matches('/'));
    let Ok(body) = std::fs::read(&file) else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        return;
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    if stall.is_some() {
        let _ = stream.write_all(&body[..body.len() / 2]);
        std::thread::sleep(Duration::from_secs(3));
        return;
    }
    let _ = stream.write_all(&body);
}

/// Checks and downloads under `neyuki run`, where the script passes the
/// URL, key, identifier and version itself. `os.args()` is the directory
/// the server publishes and its port.
const CHECKS: &str = r#"local update = require("@neyuki/update")
local crypto = require("@neyuki/crypto")
local fs = require("@neyuki/fs")
local string = require("@neyuki/string")

local site, port = os.args()[1], os.args()[2]
local BASE = "http://127.0.0.1:" .. port
local APP = "test.neyuki.update"
local target = update.config().target
local keys = crypto.generateKeyPair("ed25519")
local otherKeys = crypto.generateKeyPair("ed25519")

-- Publishes `payload` and a manifest for it, as `neyuki update manifest`
-- would. `options` can sign it with another key, sign another version than
-- it states, or publish it for another app or target.
local function publish(payload, options)
    options = options ?? {}
    local version = options.version ?? "1.1.0"
    local r = {
        app = options.app ?? APP,
        version = options.signedVersion ?? version,
        target = target,
        size = #payload,
        sha256 = crypto.hash(payload),
        notes = "Faster search.",
    }
    local message = "neyuki-update-v1\napp: " .. r.app .. "\nversion: " .. r.version
        .. "\ntarget: " .. r.target .. "\nsize: " .. tostring(r.size)
        .. "\nsha256: " .. r.sha256 .. "\nnotes-sha256: " .. crypto.hash(r.notes) .. "\n"
    local targets = {}
    targets[options.target ?? target] = {
        url = BASE .. (options.path ?? "/payload"),
        size = r.size,
        sha256 = r.sha256,
        signature = crypto.sign(message, options.key ?? keys.privateKey),
    }
    fs.write(fs.join(site, "latest.json"), json.encode({
        format = 1, app = r.app, version = version, notes = r.notes, targets = targets,
    }))
    fs.write(fs.join(site, "payload"), options.serve ?? payload)
end

local options = { url = BASE .. "/latest.json", pubkey = keys.publicKey, app = APP, version = "1.0.0" }

local function with(extra)
    local merged = {}
    for k, v in pairs(options) do merged[k] = v end
    for k, v in pairs(extra) do merged[k] = v end
    return merged
end

-- `fn(...)` raises an error that mentions `needle`.
local function expectFails(needle, what, fn, ...)
    local ok, err = try(fn, ...)
    assert(not ok, what .. " should fail")
    assert(string.find(tostring(err), needle, 1, true) != nil, what .. ": unexpected error " .. tostring(err))
end

-- More than one read buffer, so progress is reported more than once.
local payload = string.rep("new version of the app\n", 12000)

-- A good update: checked, then downloaded with progress.
publish(payload)
local release = update.check(options)
assert(release != nil, "a newer version is available")
assert(release.version == "1.1.0" and release.current == "1.0.0", "versions are reported")
assert(release.app == APP and release.target == target, "app and target are reported")
assert(release.size == #payload and release.sha256 == crypto.hash(payload), "size and hash are reported")
assert(release.notes == "Faster search.", "notes are reported")
assert(release.downgrade == false, "an upgrade is no downgrade")
assert(not try(function() release.version = "9.9.9" end), "the release is frozen")

local calls, last, total = 0, -1, nil
local path = update.download(release, {
    onProgress = function(received, size)
        assert(received >= last, "progress only grows")
        calls += 1
        last = received
        total = size
    end,
})
assert(fs.read(path) == payload, "the downloaded file is the payload")
assert(calls >= 2 and last == #payload and total == #payload, "progress reaches the total")
local dir = fs.dirname(path)

-- The downloaded file installs.
local exe = fs.join(dir, "app")
fs.write(exe, "old version")
assert(update.install(release, path, { exe = exe }) == exe, "install returns what it replaced")
assert(fs.read(exe) == payload, "the app is replaced with the update")
assert(#fs.list(dir) == 1, "the downloaded file is gone")

-- A download suspends only the task that started it.
publish(payload, { path = "/slow/payload" })
local slow = update.check(options)
local ticks, done = 0, nil
task.spawn(function()
    done = update.download(slow)
end)
task.spawn(function()
    while done == nil do
        task.wait(0.01)
        ticks += 1
    end
end)
local waited = 0
while done == nil and waited < 30 do waited += task.wait(0.01) end
assert(done != nil and fs.read(done) == payload, "the download in a task finishes")
assert(ticks >= 5, "other tasks ran while it waited: " .. tostring(ticks))

-- The same version, or an older one, is no update unless downgrades are
-- allowed.
publish(payload, { version = "1.0.0" })
assert(update.check(options) == nil, "the same version is not an update")
publish(payload, { version = "0.9.0" })
assert(update.check(options) == nil, "an older version is not an update")
local down = update.check(with({ allowDowngrade = true }))
assert(down != nil and down.version == "0.9.0" and down.downgrade == true, "downgrades can be allowed")
assert(fs.read(update.download(down)) == payload, "an allowed downgrade downloads")

-- A payload that does not match the signed hash is refused and deleted.
publish(payload, { serve = string.rep("NEW VERSION OF THE APP\n", 12000) })
release = update.check(options)
assert(release != nil, "the manifest itself is fine")
local downloads = fs.join(dir, "downloads")
fs.mkdir(downloads)
expectFails("does not match the SHA-256", "a payload with the wrong hash", update.download, release, { dir = downloads })
-- One larger than the signed size is cut off, one smaller is refused.
publish(payload, { serve = payload .. "extra" })
expectFails("larger than", "a payload larger than signed", update.download, release, { dir = downloads })
publish(payload, { serve = string.sub(payload, 2) })
expectFails("but its manifest signs", "a payload smaller than signed", update.download, release, { dir = downloads })
assert(#fs.list(downloads) == 0, "refused downloads are deleted")

-- A failing progress callback ends the download, and one that stops
-- arriving is given up after the timeout.
publish(payload)
release = update.check(options)
expectFails("enough", "a failing callback", update.download, release, {
    dir = downloads,
    onProgress = function() error("enough") end,
})
publish(payload, { path = "/stall/payload" })
release = update.check(options)
expectFails("nothing arrived for 0.5 seconds", "a stalled download", update.download, release, { dir = downloads, timeout = 0.5 })
waited = 0
while #fs.list(downloads) > 0 and waited < 30 do waited += task.wait(0.05) end
assert(#fs.list(downloads) == 0, "abandoned downloads are deleted")

-- Redirects are followed, but only to where an update may come from.
publish(payload, { path = "/to?/payload" })
release = update.check(with({ url = BASE .. "/to?" .. BASE .. "/latest.json" }))
assert(fs.read(update.download(release, { dir = downloads })) == payload, "redirects are followed")
expectFails("https://", "a redirect to plain http", update.check, with({ url = BASE .. "/to?http://example.com/latest.json" }))
expectFails("too many redirects", "a redirect loop", update.check, with({ url = BASE .. "/to?" .. string.rep("/to?", 20) }))

-- A signature over other contents, or by another key, does not verify.
publish(payload, { signedVersion = "1.0.1" })
expectFails("does not verify", "a bad signature", update.check, options)
publish(payload, { key = otherKeys.privateKey })
expectFails("does not verify", "a signature by another key", update.check, options)
publish(payload)
expectFails("does not verify", "checking with another key", update.check, with({ pubkey = otherKeys.publicKey }))

-- A manifest for another app, or with no build for this target.
publish(payload, { app = "test.neyuki.other" })
expectFails("for the app 'test.neyuki.other'", "a manifest for another app", update.check, options)
publish(payload, { target = "sparc-plan9" })
assert(update.check(options) == nil, "no build for this target means no update")

-- Broken manifests and missing files raise errors.
fs.write(fs.join(site, "latest.json"), "{ not json")
expectFails("not valid", "a broken manifest", update.check, options)
expectFails("404", "a missing manifest", update.check, with({ url = BASE .. "/nowhere.json" }))

fs.remove(dir, true)
print("[pass] update checks")
"#;

#[test]
fn checks_and_downloads_are_verified() {
    const PORT: u16 = 17394;
    let dir = scratch("checks");
    let site = dir.join("site");
    std::fs::create_dir_all(&site).expect("create site");
    serve(site.clone(), PORT);
    let script = dir.join("checks.nyk");
    std::fs::write(&script, CHECKS).expect("write the script");
    let out = ok(
        neyuki()
            .arg("run")
            .arg(&script)
            .arg(&site)
            .arg(PORT.to_string())
            .output()
            .expect("run the script"),
        "the update checks",
    );
    assert!(out.contains("[pass] update checks"), "{}", out);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Under the sandbox, the network permission covers redirects, and a download
/// needs to be allowed to write where it goes.
#[test]
fn the_sandbox_covers_redirects_and_files() {
    const PORT: u16 = 17396;
    let dir = scratch("sandbox");
    let site = dir.join("site");
    let downloads = dir.join("downloads");
    std::fs::create_dir_all(&site).expect("create site");
    std::fs::create_dir_all(&downloads).expect("create downloads");
    serve(site.clone(), PORT);

    let signer = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let mut release = updater::Release {
        app: "test.neyuki.sandbox".to_string(),
        version: "1.1.0".to_string(),
        target: updater::current_target(),
        url: format!("http://127.0.0.1:{PORT}/to?http://localhost:{PORT}/payload"),
        size: 7,
        sha256: updater::sha256_hex(b"payload"),
        signature: String::new(),
        notes: None,
    };
    release.signature = updater::sign(&signer, &release).expect("sign");
    let mut targets = serde_json::Map::new();
    targets.insert(
        release.target.clone(),
        serde_json::json!({
            "url": release.url, "size": release.size,
            "sha256": release.sha256, "signature": release.signature,
        }),
    );
    let manifest = serde_json::json!({
        "format": 1, "app": release.app, "version": release.version, "targets": targets,
    });
    std::fs::write(site.join("latest.json"), manifest.to_string()).expect("write the manifest");
    std::fs::write(site.join("payload"), "payload").expect("write the payload");

    let script = dir.join("sandbox.nyk");
    std::fs::write(
        &script,
        r#"local update = require("@neyuki/update")
local string = require("@neyuki/string")
local base, pubkey, downloads = os.args()[1], os.args()[2], os.args()[3]
local options = { url = base .. "/latest.json", pubkey = pubkey, app = "test.neyuki.sandbox", version = "1.0.0" }
local function denied(what, fn, ...)
    local ok, err = try(fn, ...)
    assert(not ok, what .. " should be denied")
    assert(string.find(tostring(err), "permission denied", 1, true) != nil, what .. ": " .. tostring(err))
end
local release = update.check(options)
assert(release.version == "1.1.0", "the allowed host answers")
denied("a download redirected to another host", update.download, release, { dir = downloads })
denied("a download into the temporary directory", update.download, release)
options.url = base .. "/to?http://localhost/latest.json"
denied("a manifest redirected to another host", update.check, options)
options.url = "https://example.com/latest.json"
denied("another host", update.check, options)
denied("replacing a file outside", update.install, release, downloads .. "/x", { exe = downloads .. "/../site/payload" })
denied("restarting", update.restart, { exe = downloads .. "/x" })
print("[pass] sandbox")
"#,
    )
    .expect("write the script");
    let out = ok(
        neyuki()
            .arg("run")
            .arg(format!("--allow-net=127.0.0.1:{PORT}"))
            .arg("--allow-read")
            .arg(format!("--allow-write={}", downloads.display()))
            .arg(&script)
            .arg(format!("http://127.0.0.1:{PORT}"))
            .arg(updater::public_key_text(&signer.verifying_key()))
            .arg(&downloads)
            .output()
            .expect("run the script"),
        "the sandboxed update",
    );
    assert!(out.contains("[pass] sandbox"), "{}", out);
    assert_eq!(std::fs::read_dir(&downloads).expect("list").count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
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

/// Writes down which version ran and whether it may read the environment.
const MAIN: &str = r#"local update = require("@neyuki/update")
local fs = require("@neyuki/fs")
local marker = os.args()[1]
local config = update.config()
assert(config.built, "a built app")
assert(config.app == "test.neyuki.updater", "the identifier is built in")
fs.write(marker .. ".part", config.target .. " " .. tostring((try(os.getenv, "PATH"))))
fs.rename(marker .. ".part", marker .. "." .. config.version)
if config.version == "1.0.0" then
    assert(not try(update.check, { pubkey = "another" }), "the key cannot be replaced")
    local release = update.check()
    assert(release != nil and release.version == "1.1.0", "1.1.0 is available")
    local path = update.download(release)
    update.install(release, path)
    update.restart()
end
"#;

fn write_project(dir: &Path, version: &str, url: &str, pubkey: &str) {
    std::fs::write(
        dir.join("neyuki.toml"),
        format!(
            "[package]\nname = \"updater-test\"\nversion = \"{version}\"\n\n\
             [app]\nname = \"Updater Test\"\nidentifier = \"test.neyuki.updater\"\nconsole = true\n\n\
             [app.update]\nurl = \"{url}\"\npubkey = \"{pubkey}\"\n"
        ),
    )
    .expect("write neyuki.toml");
    std::fs::write(dir.join("main.nyk"), MAIN).expect("write main.nyk");
}

/// Builds 1.0.0 and 1.1.0 of an app with `flags`, publishes 1.1.0, runs 1.0.0
/// with `start` and waits until 1.1.0 has taken its place. `file` is the
/// name of what gets updated. Returns what each version wrote down.
fn update_an_app(
    name: &str,
    port: u16,
    flags: &[&str],
    file: &str,
    start: impl Fn(&Path) -> Command,
) -> [String; 2] {
    let dir = scratch(name);
    let (key, pubkey) = keygen(&dir, "update.key");
    let url = format!("http://127.0.0.1:{port}/latest.json");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).expect("create project");
    let (old, new) = (dir.join("v1").join(file), dir.join("v2").join(file));
    for (version, out) in [("1.0.0", &old), ("1.1.0", &new)] {
        write_project(&project, version, &url, &pubkey);
        ok(
            neyuki()
                .arg("build")
                .args(flags)
                .arg("-o")
                .arg(out)
                .arg(&project)
                .output()
                .expect("run build"),
            "building the app",
        );
    }

    let site = dir.join("site");
    ok(
        neyuki()
            .args(["update", "manifest", "--key"])
            .arg(&key)
            .args(["--base-url", &format!("http://127.0.0.1:{port}/")])
            .arg("-o")
            .arg(site.join("latest.json"))
            .arg(&new)
            .output()
            .expect("run manifest"),
        "update manifest",
    );
    std::fs::copy(&new, site.join(file)).expect("publish the payload");
    serve(site, port);

    let marker = dir.join("marker");
    let mark = |version: &str| dir.join(format!("marker.{version}"));
    ok(
        start(&old).arg(&marker).output().expect("run 1.0.0"),
        "running 1.0.0",
    );
    // On Unix the new version replaced the process; on Windows it was
    // started separately, so give it a moment.
    let started = Instant::now();
    while !mark("1.1.0").exists() && started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let wrote = ["1.0.0", "1.1.0"]
        .map(|version| std::fs::read_to_string(mark(version)).expect("the version ran"));
    assert!(
        std::fs::read(&old).expect("read the updated app")
            == std::fs::read(&new).expect("read the new build"),
        "the old version was replaced with the new one"
    );

    // Windows could not delete the old executable while it ran; a later
    // start does.
    let leftovers = || {
        std::fs::read_dir(dir.join("v1"))
            .expect("list")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".update-"))
            .count()
    };
    while leftovers() > 0 && started.elapsed() < Duration::from_secs(90) {
        std::thread::sleep(Duration::from_millis(200));
        ok(
            start(&old).arg(&marker).output().expect("run 1.1.0"),
            "running 1.1.0",
        );
    }
    assert_eq!(leftovers(), 0, "nothing is left beside the app");
    let _ = std::fs::remove_dir_all(&dir);
    wrote
}

#[test]
fn an_executable_updates_itself_and_restarts() {
    let file = if cfg!(windows) { "app.exe" } else { "app" };
    if cfg!(target_os = "macos") {
        // `neyuki build` makes a `.app` there, whose executable is inside.
        return;
    }
    let wrote = update_an_app("exe", 17395, &["--console"], file, |app| Command::new(app));
    let target = updater::current_target();
    assert_eq!(wrote, [format!("{target} true"), format!("{target} true")]);
}

#[test]
fn an_app_without_a_runtime_updates_itself_with_the_same_permissions() {
    let wrote = update_an_app("nykpak", 17397, &["--no-runtime"], "app.nykpak", |app| {
        let mut command = neyuki();
        command.args([
            "run",
            "--allow-net",
            "--allow-read",
            "--allow-write",
            "--allow-run",
            "--timeout=300s",
            "--",
        ]);
        command.arg(app);
        command
    });
    assert_eq!(wrote, ["nykpak false", "nykpak false"]);
}

/// What `update manifest` makes of a `.app`, installed over an older one. It
/// needs no macOS: the bundle is a directory, and its target is given.
#[cfg(unix)]
#[test]
fn a_published_app_bundle_replaces_the_old_one() {
    use std::os::unix::fs::PermissionsExt;
    const PORT: u16 = 17399;
    let dir = scratch("app-bundle");
    let (key, pubkey) = keygen(&dir, "update.key");
    let (old, new) = (dir.join("v1/Notes.app"), dir.join("v2/Notes.app"));
    for (app, version) in [(&old, "one"), (&new, "two")] {
        for file in ["Contents/MacOS/notes", "Contents/Resources/data.bin"] {
            let path = app.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
            std::fs::write(&path, version).expect("write a bundle file");
        }
        std::fs::write(app.join(format!("Contents/only-{version}")), "").expect("write");
    }
    let site = dir.join("site");
    let publish = |app: &Path| {
        neyuki()
            .args(["update", "manifest", "--key"])
            .arg(&key)
            .args(["--base-url", &format!("http://127.0.0.1:{PORT}/")])
            .args(["--version", "2.0.0", "--app", "test.neyuki.bundle"])
            .arg("-o")
            .arg(site.join("latest.json"))
            .arg(format!("{}=aarch64-macos", app.display()))
            .output()
            .expect("run manifest")
    };
    ok(publish(&new), "update manifest");
    serve(site.clone(), PORT);
    let script = dir.join("bundle.nyk");
    std::fs::write(
        &script,
        r#"local update = require("@neyuki/update")
local base, pubkey, app = os.args()[1], os.args()[2], os.args()[3]
local release = update.check({ url = base .. "/latest.json", pubkey = pubkey,
    app = "test.neyuki.bundle", version = "1.0.0", target = "aarch64-macos" })
assert(update.install(release, update.download(release), { exe = app }) == app)
"#,
    )
    .expect("write the script");
    ok(
        neyuki()
            .arg("run")
            .arg(&script)
            .arg(format!("http://127.0.0.1:{PORT}"))
            .arg(&pubkey)
            .arg(&old)
            .output()
            .expect("run the script"),
        "installing the bundle",
    );
    let exe = old.join("Contents/MacOS/notes");
    assert_eq!(std::fs::read_to_string(&exe).expect("read"), "two");
    let mode = std::fs::metadata(&exe).expect("stat").permissions().mode();
    assert_eq!(mode & 0o777, 0o755, "the executable is executable");
    assert!(old.join("Contents/only-two").exists());
    assert!(!old.join("Contents/only-one").exists());
    assert_eq!(std::fs::read_dir(dir.join("v1")).expect("list").count(), 1);

    // An archive cannot carry a link, so one is refused before it is signed.
    std::os::unix::fs::symlink("/etc/passwd", new.join("Contents/link")).expect("link");
    let refused = publish(&new);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("symbolic link"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A macOS `.app` is published as an archive and replaced whole.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_app_updates_itself_and_restarts() {
    const PORT: u16 = 17398;
    let dir = scratch("macos-app");
    let (key, pubkey) = keygen(&dir, "update.key");
    let url = format!("http://127.0.0.1:{PORT}/latest.json");
    let project = dir.join("project");
    std::fs::create_dir_all(&project).expect("create project");
    let (old, new) = (dir.join("v1/Notes.app"), dir.join("v2/Notes.app"));
    for (version, out) in [("1.0.0", &old), ("1.1.0", &new)] {
        write_project(&project, version, &url, &pubkey);
        ok(
            neyuki()
                .args(["build", "-o"])
                .arg(out)
                .arg(&project)
                .output()
                .expect("run build"),
            "building the app",
        );
    }
    let site = dir.join("site");
    ok(
        neyuki()
            .args(["update", "manifest", "--key"])
            .arg(&key)
            .args(["--base-url", &format!("http://127.0.0.1:{PORT}/")])
            .arg("-o")
            .arg(site.join("latest.json"))
            .arg(&new)
            .output()
            .expect("run manifest"),
        "update manifest",
    );
    serve(site, PORT);
    let exe = std::fs::read_dir(old.join("Contents/MacOS"))
        .expect("list")
        .flatten()
        .next()
        .expect("an executable")
        .path();
    ok(
        Command::new(exe)
            .arg(dir.join("marker"))
            .output()
            .expect("run 1.0.0"),
        "running 1.0.0",
    );
    assert!(dir.join("marker.1.1.0").exists(), "1.1.0 ran");
    for file in ["Contents/Info.plist", "Contents/Resources/app.nykpak"] {
        assert!(
            std::fs::read(old.join(file)).expect("read")
                == std::fs::read(new.join(file)).expect("read"),
            "{file} was replaced"
        );
    }
    assert_eq!(std::fs::read_dir(dir.join("v1")).expect("list").count(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}
