//! `neyuki update`: the publisher's side of `@neyuki/update`. `keygen`
//! makes the Ed25519 key pair releases are signed with, and `manifest`
//! signs the output of `neyuki build` and writes the update manifest that
//! apps check (the format is in `updater::parse_manifest`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::bundle::Bundle;
use super::updater::{self, Release};

const USAGE: &str = "Usage: neyuki update <command> [options]

Commands:
  keygen [--out <file>] [--force]
                        Make the key pair updates are signed with. The
                        private key goes to ~/.neyuki/keys/update.key (or
                        --out), never into a project; the public key is
                        printed for [app.update] pubkey in neyuki.toml.
  pubkey [--key <file>] Print the public key of a private key.
  manifest --base-url <url> [options] <artifact>[=<target>]...
                        Sign built apps and write the update manifest.
    --base-url <url>    Where the artifacts will be uploaded; each one's
                        URL is this plus its file name
    -o, --out <file>    The manifest to write (default: dist/latest.json)
    --key <file>        The private key (default: $NEYUKI_UPDATE_KEY, which
                        holds the key itself, else ~/.neyuki/keys/update.key)
    --notes <text>      Release notes (or --notes-file <file>)
    --version <x.y.z>   The version, for artifacts without app metadata
    --app <identifier>  The app identifier, likewise (native builds)
    --allow-key-change  Sign apps built with another public key than the
                        signing key's, to move your users to that key

An artifact is what `neyuki build` wrote: an executable, a macOS .app
(archived into <name>.app.tar.gz next to the manifest) or a --no-runtime
.nykpak. Its target is read from it unless given as <file>=<target>
(x86_64-linux, aarch64-macos, x86_64-windows, nykpak, ...).";

pub fn run_cli(args: &[String]) -> Result<(), String> {
    let Some((command, rest)) = args.split_first() else {
        return Err(USAGE.to_string());
    };
    match command.as_str() {
        "-h" | "--help" | "help" => {
            println!("{}", USAGE);
            Ok(())
        }
        "keygen" => keygen(rest),
        "pubkey" => pubkey(rest),
        "manifest" | "sign" => manifest(rest),
        other => Err(format!("unknown update command '{}'\n\n{}", other, USAGE)),
    }
}

/// Splits `--flag value` options from positional arguments.
struct Parsed {
    values: BTreeMap<&'static str, String>,
    flags: Vec<&'static str>,
    positional: Vec<String>,
}

fn parse(
    args: &[String],
    with_value: &[(&'static str, &'static str)],
    flags: &[&'static str],
) -> Result<Parsed, String> {
    let mut parsed = Parsed {
        values: BTreeMap::new(),
        flags: Vec::new(),
        positional: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some((_, name)) = with_value
            .iter()
            .find(|(spelling, name)| arg == spelling || arg == name)
        {
            let value = iter
                .next()
                .ok_or_else(|| format!("{} expects a value\n\n{}", arg, USAGE))?;
            parsed.values.insert(name, value.clone());
        } else if let Some(flag) = flags.iter().find(|flag| arg == *flag) {
            parsed.flags.push(flag);
        } else if arg == "-h" || arg == "--help" {
            return Err(USAGE.to_string());
        } else if arg.starts_with('-') {
            return Err(format!("unknown option '{}'\n\n{}", arg, USAGE));
        } else {
            parsed.positional.push(arg.clone());
        }
    }
    Ok(parsed)
}

/// Where `keygen` puts the key and `manifest` looks for it by default.
fn default_key_path() -> Result<PathBuf, String> {
    Ok(crate::pkg::paths::neyuki_home()?
        .join("keys")
        .join("update.key"))
}

/// The project or repository `path` would be inside, if any: the nearest
/// directory above it with a `neyuki.toml` or `.git`, not counting the home
/// directory and what is above it (which may hold a dotfiles repository).
fn enclosing_project(path: &Path) -> Option<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .and_then(|home| fs::canonicalize(home).ok());
    // Where the file really ends up: the part that exists, without links.
    let existing = absolute
        .ancestors()
        .skip(1)
        .find_map(|dir| fs::canonicalize(dir).ok())?;
    let mut dir = Some(existing.as_path());
    while let Some(current) = dir {
        if home.as_ref().is_some_and(|home| home.starts_with(current)) {
            return None;
        }
        if current.join("neyuki.toml").exists() || current.join(".git").exists() {
            return Some(current.to_path_buf());
        }
        dir = current.parent();
    }
    None
}

fn keygen(args: &[String]) -> Result<(), String> {
    use ed25519_dalek::SigningKey;
    use ed25519_dalek::pkcs8::EncodePrivateKey;
    use pkcs8::LineEnding;
    use rand::rand_core::UnwrapErr;
    use rand::rngs::SysRng;

    let parsed = parse(args, &[("-o", "--out")], &["--force"])?;
    if let Some(extra) = parsed.positional.first() {
        return Err(format!("unexpected argument '{}'\n\n{}", extra, USAGE));
    }
    let path = match parsed.values.get("--out") {
        Some(out) => PathBuf::from(out),
        None => default_key_path()?,
    };
    if let Some(project) = enclosing_project(&path) {
        return Err(format!(
            "refusing to write a private key inside {}: keep it out of projects and \
             repositories, for example in the default ~/.neyuki/keys/update.key",
            project.display()
        ));
    }
    let force = parsed.flags.contains(&"--force");
    if path.exists() && !force {
        return Err(format!(
            "{} already exists; apps built with its public key only accept updates \
             signed with it. Pass --force to replace it anyway.",
            path.display()
        ));
    }
    let key = SigningKey::generate(&mut UnwrapErr(SysRng));
    let pem = key
        .to_pkcs8_pem(LineEnding::LF)
        .map_err(|err| format!("cannot encode the key: {}", err))?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(parent)
            .map_err(|err| format!("cannot create {}: {}", parent.display(), err))?;
    }
    if force {
        // The old key goes only once the new one is safely on disk.
        let mut fresh = path.clone().into_os_string();
        fresh.push(format!(".new-{}", std::process::id()));
        let fresh = PathBuf::from(fresh);
        write_private(&fresh, pem.as_bytes())?;
        fs::rename(&fresh, &path).map_err(|err| {
            let _ = fs::remove_file(&fresh);
            format!("cannot replace {}: {}", path.display(), err)
        })?;
    } else {
        write_private(&path, pem.as_bytes())?;
    }
    let public = updater::public_key_text(&key.verifying_key());
    println!("wrote the private key to {}", path.display());
    println!("Keep it secret and backed up: without it, no update can reach your users.");
    println!();
    println!("Add the public key to neyuki.toml:");
    println!();
    println!("[app.update]");
    println!("url = \"https://example.com/your-app/latest.json\"");
    println!("pubkey = \"{}\"", public);
    Ok(())
}

/// Creates `path` for the private key, readable only by its owner on Unix.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .map_err(|err| format!("cannot create {}: {}", path.display(), err))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|err| format!("cannot write {}: {}", path.display(), err))
}

/// The private key: `--key`, else `$NEYUKI_UPDATE_KEY` (the PEM itself, as
/// CI secrets are), else the default file.
fn load_key(key: Option<&String>) -> Result<ed25519_dalek::SigningKey, String> {
    let (text, source) = match key {
        Some(path) => (
            fs::read_to_string(path).map_err(|err| format!("cannot read {}: {}", path, err))?,
            path.clone(),
        ),
        None => match std::env::var("NEYUKI_UPDATE_KEY") {
            Ok(text) if !text.trim().is_empty() => (text, "$NEYUKI_UPDATE_KEY".to_string()),
            _ => {
                let path = default_key_path()?;
                let text = fs::read_to_string(&path).map_err(|err| {
                    format!(
                        "cannot read the update key {}: {} (make one with `neyuki update keygen`, \
                         or pass --key)",
                        path.display(),
                        err
                    )
                })?;
                (text, path.display().to_string())
            }
        },
    };
    updater::parse_private_key(&text).map_err(|err| format!("{}: {}", source, err))
}

fn pubkey(args: &[String]) -> Result<(), String> {
    let parsed = parse(args, &[("--key", "--key")], &[])?;
    let key = load_key(parsed.values.get("--key"))?;
    println!("{}", updater::public_key_text(&key.verifying_key()));
    Ok(())
}

/// One file to upload and the targets it serves.
struct Artifact {
    /// What gets uploaded (for a `.app`, the archive written next to the
    /// manifest).
    file: PathBuf,
    targets: Vec<String>,
    meta: Option<BTreeMap<String, String>>,
}

fn bundle_meta(bundle: &Bundle) -> BTreeMap<String, String> {
    bundle
        .meta_entries()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Every file under `dir`, relative to it and `/`-separated, sorted.
fn walk_files(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
    let mut entries = fs::read_dir(dir)
        .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        .map_err(|err| format!("cannot list {}: {}", dir.display(), err))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|err| format!("cannot read {}: {}", path.display(), err))?;
        if kind.is_symlink() {
            return Err(format!(
                "{} is a symbolic link, which app bundle updates cannot carry",
                path.display()
            ));
        } else if kind.is_dir() {
            walk_files(root, &path, out)?;
        } else {
            let relative = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| format!("{} has a name that is not UTF-8", path.display()))?;
            let relative = if cfg!(windows) {
                relative.replace('\\', "/")
            } else {
                relative.to_string()
            };
            let bytes = fs::read(&path)
                .map_err(|err| format!("cannot read {}: {}", path.display(), err))?;
            out.push((relative, bytes));
        }
    }
    Ok(())
}

/// Reads what `spec` (`<path>` or `<path>=<target>`) names; a `.app` is
/// archived into `out_dir`.
fn load_artifact(spec: &str, out_dir: &Path) -> Result<Artifact, String> {
    let (path, target) = match spec.rsplit_once('=') {
        // A file may have a `=` in its own name.
        Some((path, target))
            if !target.is_empty() && !target.contains(['/', '\\']) && !Path::new(spec).exists() =>
        {
            (PathBuf::from(path), Some(target.to_string()))
        }
        _ => (PathBuf::from(spec), None),
    };
    let given = |detected: Option<Vec<String>>| -> Result<Vec<String>, String> {
        match (&target, detected) {
            (Some(target), _) => Ok(vec![target.clone()]),
            (None, Some(targets)) => Ok(targets),
            (None, None) => Err(format!(
                "cannot tell which platform {} is for; name it as {}=<target>",
                path.display(),
                path.display()
            )),
        }
    };
    if path.is_dir() {
        let macos = path.join("Contents").join("MacOS");
        let exe = fs::read_dir(&macos)
            .ok()
            .and_then(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .find(|p| p.is_file())
            })
            .ok_or_else(|| format!("{} is not a macOS app bundle", path.display()))?;
        let exe_bytes =
            fs::read(&exe).map_err(|err| format!("cannot read {}: {}", exe.display(), err))?;
        let payload = path
            .join("Contents")
            .join("Resources")
            .join(super::MACOS_PAYLOAD);
        let meta = if payload.is_file() {
            Some(bundle_meta(&Bundle::from_payload_file(&payload)?))
        } else {
            None
        };
        let mut files = Vec::new();
        walk_files(&path, &path, &mut files)?;
        let archive = crate::pkg::tarball::pack(&files)?;
        // What an app would refuse to unpack is not worth signing.
        crate::pkg::tarball::unpack_to_memory_up_to(
            &archive,
            crate::vm::libs::update::MAX_APP_BUNDLE,
        )
        .map_err(|err| format!("{}: {}", path.display(), err))?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "app.app".to_string());
        fs::create_dir_all(out_dir)
            .map_err(|err| format!("cannot create {}: {}", out_dir.display(), err))?;
        let file = out_dir.join(format!("{}.tar.gz", name));
        fs::write(&file, archive)
            .map_err(|err| format!("cannot write {}: {}", file.display(), err))?;
        return Ok(Artifact {
            file,
            targets: given(super::target::runtime_targets(&exe_bytes))?,
            meta,
        });
    }
    if !path.is_file() {
        return Err(format!("{} does not exist", path.display()));
    }
    if path.extension().is_some_and(|ext| ext == "nykpak") {
        let bundle = Bundle::from_payload_file(&path)?;
        let targets = given(Some(vec![updater::PORTABLE_TARGET.to_string()]))?;
        return Ok(Artifact {
            file: path,
            targets,
            meta: Some(bundle_meta(&bundle)),
        });
    }
    let bytes =
        fs::read(&path).map_err(|err| format!("cannot read {}: {}", path.display(), err))?;
    let meta = Bundle::from_executable(&path)?.map(|bundle| bundle_meta(&bundle));
    let targets = given(super::target::runtime_targets(&bytes))?;
    Ok(Artifact {
        targets,
        file: path,
        meta,
    })
}

/// `s` with everything but unreserved URL characters percent-encoded.
fn encode_path_segment(s: &str) -> String {
    let mut out = String::new();
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

/// One value every artifact agrees on, or the flag that gives it.
fn agreed(
    key: &str,
    flag: Option<&String>,
    flag_name: &str,
    artifacts: &[Artifact],
) -> Result<String, String> {
    let mut found: Option<(String, &Path)> = None;
    for artifact in artifacts {
        let Some(value) = artifact.meta.as_ref().and_then(|meta| meta.get(key)) else {
            continue;
        };
        match &found {
            Some((first, path)) if first != value => {
                return Err(format!(
                    "{} has {} {} but {} has {}",
                    path.display(),
                    key,
                    first,
                    artifact.file.display(),
                    value
                ));
            }
            Some(_) => {}
            None => found = Some((value.clone(), &artifact.file)),
        }
    }
    match (flag, found) {
        (Some(flag), Some((value, path))) if *flag != value => Err(format!(
            "{} {} does not match {} {} built into {}",
            flag_name,
            flag,
            key,
            value,
            path.display()
        )),
        (Some(flag), _) => Ok(flag.clone()),
        (None, Some((value, _))) => Ok(value),
        (None, None) => Err(format!(
            "the artifacts carry no app metadata (native builds do not); pass {}",
            flag_name
        )),
    }
}

fn manifest(args: &[String]) -> Result<(), String> {
    let parsed = parse(
        args,
        &[
            ("--base-url", "--base-url"),
            ("-o", "--out"),
            ("--key", "--key"),
            ("--notes", "--notes"),
            ("--notes-file", "--notes-file"),
            ("--version", "--version"),
            ("--app", "--app"),
        ],
        &["--allow-key-change"],
    )?;
    let base = parsed
        .values
        .get("--base-url")
        .ok_or_else(|| format!("--base-url is required\n\n{}", USAGE))?;
    updater::check_url(base)?;
    if parsed.positional.is_empty() {
        return Err(format!("name at least one built app to sign\n\n{}", USAGE));
    }
    let out = parsed
        .values
        .get("--out")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new("dist").join("latest.json"));
    let out_dir = match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let notes = match (
        parsed.values.get("--notes"),
        parsed.values.get("--notes-file"),
    ) {
        (Some(_), Some(_)) => return Err("give --notes or --notes-file, not both".to_string()),
        (Some(notes), None) => Some(notes.clone()),
        (None, Some(path)) => {
            Some(fs::read_to_string(path).map_err(|err| format!("cannot read {}: {}", path, err))?)
        }
        (None, None) => None,
    };
    let key = load_key(parsed.values.get("--key"))?;
    let public = updater::public_key_text(&key.verifying_key());
    let allow_key_change = parsed.flags.contains(&"--allow-key-change");

    let artifacts = parsed
        .positional
        .iter()
        .map(|spec| load_artifact(spec, &out_dir))
        .collect::<Result<Vec<_>, String>>()?;
    let version = agreed(
        "version",
        parsed.values.get("--version"),
        "--version",
        &artifacts,
    )?;
    updater::Version::parse(&version)?;
    let app = agreed(
        "identifier",
        parsed.values.get("--app"),
        "--app",
        &artifacts,
    )?;
    for artifact in &artifacts {
        match artifact
            .meta
            .as_ref()
            .and_then(|meta| meta.get("update.pubkey"))
        {
            Some(built) if *built != public && !allow_key_change => {
                return Err(format!(
                    "{} was built with another update key ({}) than the one signing ({}); \
                     the apps already out there would refuse this update. If this \
                     release is to move them to the new key, sign it with the old one \
                     and pass --allow-key-change.",
                    artifact.file.display(),
                    built,
                    public
                ));
            }
            None if artifact.meta.is_some() => eprintln!(
                "warning: {} was built without [app.update], so it cannot update itself \
                 to the release after this one",
                artifact.file.display()
            ),
            _ => {}
        }
    }

    let mut targets = serde_json::Map::new();
    let mut uploads = Vec::new();
    for artifact in &artifacts {
        let bytes = fs::read(&artifact.file)
            .map_err(|err| format!("cannot read {}: {}", artifact.file.display(), err))?;
        let file_name = artifact
            .file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| format!("{} has no file name", artifact.file.display()))?;
        let url = format!(
            "{}{}{}",
            base,
            if base.ends_with('/') { "" } else { "/" },
            encode_path_segment(&file_name)
        );
        for target in &artifact.targets {
            if targets.contains_key(target) {
                return Err(format!("two artifacts are for {}", target));
            }
            let mut release = Release {
                app: app.clone(),
                version: version.clone(),
                target: target.clone(),
                url: url.clone(),
                size: bytes.len() as u64,
                sha256: updater::sha256_hex(&bytes),
                signature: String::new(),
                notes: notes.clone(),
            };
            release.signature = updater::sign(&key, &release)?;
            targets.insert(
                target.clone(),
                serde_json::json!({
                    "url": release.url,
                    "size": release.size,
                    "sha256": release.sha256,
                    "signature": release.signature,
                }),
            );
        }
        uploads.push((artifact.file.clone(), url));
    }
    let mut manifest = serde_json::Map::new();
    manifest.insert("format".to_string(), updater::FORMAT.into());
    manifest.insert("app".to_string(), app.clone().into());
    manifest.insert("version".to_string(), version.clone().into());
    if let Some(notes) = &notes {
        manifest.insert("notes".to_string(), notes.clone().into());
    }
    manifest.insert("targets".to_string(), serde_json::Value::Object(targets));
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(manifest))
        .map_err(|err| format!("cannot write the manifest: {}", err))?;
    fs::create_dir_all(&out_dir)
        .map_err(|err| format!("cannot create {}: {}", out_dir.display(), err))?;
    fs::write(&out, format!("{}\n", text))
        .map_err(|err| format!("cannot write {}: {}", out.display(), err))?;

    println!("signed {} {} and wrote {}", app, version, out.display());
    println!("Upload:");
    for (file, url) in &uploads {
        println!("  {} -> {}", file.display(), url);
    }
    println!(
        "then {} to the [app.update] url, last, so no app sees it before its files.",
        out.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_segments_are_encoded() {
        assert_eq!(encode_path_segment("My App 1.2.exe"), "My%20App%201.2.exe");
        assert_eq!(encode_path_segment("notes"), "notes");
    }

    #[test]
    fn keys_are_refused_inside_projects() {
        let dir = std::env::temp_dir().join(format!("neyuki-keygen-{}", std::process::id()));
        let project = dir.join("project");
        fs::create_dir_all(project.join("sub")).unwrap();
        fs::write(project.join("neyuki.toml"), "[package]\nname = \"p\"\n").unwrap();
        assert_eq!(
            enclosing_project(&project.join("sub").join("update.key")),
            // Links and Windows short names in the temporary path are resolved.
            Some(fs::canonicalize(&project).unwrap())
        );
        assert_eq!(enclosing_project(&dir.join("update.key")), None);
        let err = keygen(&[
            "--out".to_string(),
            project.join("k.key").display().to_string(),
        ])
        .unwrap_err();
        assert!(err.contains("refusing"), "{}", err);
        assert!(!project.join("k.key").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
