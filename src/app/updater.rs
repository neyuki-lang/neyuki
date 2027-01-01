//! Signed updates for built apps: the update manifest, its signatures, and
//! downloading and installing what it names.
//!
//! The VM (`src/vm/libs/update.rs`), the native runtime
//! (`crates/nyk_rt/src/updatelib.rs`, which includes this file with
//! `#[path]`) and `neyuki update` (`src/app/update_cli.rs`) share it, so it
//! only uses `std` and crates that both `Cargo.toml` files list.
//!
//! A publisher signs, with an Ed25519 key, one line-based message per build
//! of a release (see [`signed_message`]): the app identifier, the version,
//! the target, the size and SHA-256 of the file, and a hash of the release
//! notes. An app verifies that signature with the public key it was built
//! with before it trusts anything the manifest says, and checks the size
//! and SHA-256 of what it downloads against the signed values before it
//! replaces anything.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
pub use ed25519_dalek::VerifyingKey as PublicKey;
use ed25519_dalek::pkcs8::{DecodePrivateKey, DecodePublicKey};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};

/// The `format` of the manifests this code reads and writes.
pub const FORMAT: u64 = 1;

/// The first line of every signed message, so a signature made for
/// anything else (or for another version of this scheme) never verifies.
pub const CONTEXT: &str = "neyuki-update-v1";

/// The target of an app built with `neyuki build --no-runtime`: a `.nykpak`
/// runs on any platform's Neyuki.
pub const PORTABLE_TARGET: &str = "nykpak";

/// The largest manifest `check` reads.
const MAX_MANIFEST: u64 = 1024 * 1024;

/// How long `check` waits for the manifest, and a download for the
/// response head, when no timeout is given.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest timeout that is taken literally; a longer one is this.
const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// How many redirects a request follows.
const MAX_REDIRECTS: usize = 5;

/// The suffix of what an update moves aside, which `cleanup` removes.
const OLD_SUFFIX: &str = ".update-old";

/// The infix of the files an install writes next to what it replaces.
const NEW_INFIX: &str = ".update-new-";

/// The target this program runs as, named as `pkg::native::current_target`
/// names it: `x86_64-linux`, `aarch64-macos`, `x86_64-windows`,
/// `x86_64-linux-musl`.
pub fn current_target() -> String {
    let os = std::env::consts::OS;
    if cfg!(all(target_os = "linux", target_env = "musl")) {
        format!("{}-{}-musl", std::env::consts::ARCH, os)
    } else {
        format!("{}-{}", std::env::consts::ARCH, os)
    }
}

// ---- versions ---------------------------------------------------------------

/// A semantic version (`1.4.0`, `2.0.0-beta.2`); build metadata after `+`
/// must be well formed but is otherwise ignored, as semver precedence
/// ignores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<String>,
}

impl Version {
    /// Parses `1.2.3`, `1.2.3-rc.1` or `1.2.3+build`, with an optional
    /// leading `v`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let bad = || format!("'{}' is not a version like 1.2.3", text.escape_debug());
        let core = text.strip_prefix('v').unwrap_or(text);
        let identifiers = |text: &str| -> Result<Vec<String>, String> {
            let parts: Vec<String> = text.split('.').map(str::to_string).collect();
            let valid = |p: &String| {
                !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            };
            if parts.iter().all(valid) {
                Ok(parts)
            } else {
                Err(bad())
            }
        };
        let core = match core.split_once('+') {
            Some((core, build)) => {
                identifiers(build)?;
                core
            }
            None => core,
        };
        let (core, pre) = match core.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (core, None),
        };
        let numbers: Vec<&str> = core.split('.').collect();
        if numbers.len() != 3 {
            return Err(bad());
        }
        let number = |s: &str| -> Result<u64, String> {
            if s.is_empty()
                || !s.bytes().all(|b| b.is_ascii_digit())
                || (s.len() > 1 && s.starts_with('0'))
            {
                return Err(bad());
            }
            s.parse().map_err(|_| bad())
        };
        let pre = match pre {
            None => Vec::new(),
            Some(pre) => {
                let parts = identifiers(pre)?;
                if parts
                    .iter()
                    .any(|p| is_number(p) && p.len() > 1 && p.starts_with('0'))
                {
                    return Err(bad());
                }
                parts
            }
        };
        Ok(Self {
            major: number(numbers[0])?,
            minor: number(numbers[1])?,
            patch: number(numbers[2])?,
            pre,
        })
    }
}

fn is_number(identifier: &str) -> bool {
    identifier.bytes().all(|b| b.is_ascii_digit())
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    /// Semver 2.0 precedence: a pre-release sorts before its release, and
    /// pre-release identifiers compare numerically when both are numbers.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let core =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if core != Ordering::Equal {
            return core;
        }
        match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            (false, false) => {}
        }
        for (a, b) in self.pre.iter().zip(&other.pre) {
            let order = match (is_number(a), is_number(b)) {
                // Without leading zeros, the longer number is the larger one.
                (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => a.cmp(b),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        self.pre.len().cmp(&other.pre.len())
    }
}

// ---- keys and signatures ----------------------------------------------------

/// Reads a public key: the base64 of its 32 bytes (what `neyuki update
/// keygen` prints and `[app.update] pubkey` holds) or an SPKI PEM block (what
/// `crypto.publicKey` returns).
pub fn parse_public_key(text: &str) -> Result<VerifyingKey, String> {
    let text = text.trim();
    if text.starts_with("-----BEGIN") {
        return VerifyingKey::from_public_key_pem(text)
            .map_err(|err| format!("the update public key is not a valid Ed25519 key: {}", err));
    }
    let bytes = BASE64
        .decode(text)
        .map_err(|_| "the update public key must be base64 or a PEM block".to_string())?;
    let bytes: [u8; 32] = bytes.try_into().map_err(|_| {
        "the update public key must be 32 bytes (the base64 that `neyuki update keygen` prints)"
            .to_string()
    })?;
    VerifyingKey::from_bytes(&bytes)
        .map_err(|_| "the update public key is not a valid Ed25519 key".to_string())
}

/// The base64 form of a public key, as `[app.update] pubkey` holds it.
pub fn public_key_text(key: &VerifyingKey) -> String {
    BASE64.encode(key.as_bytes())
}

/// Reads a PKCS#8 PEM private key (what `neyuki update keygen` writes and
/// `crypto.generateKeyPair` returns).
pub fn parse_private_key(pem: &str) -> Result<SigningKey, String> {
    SigningKey::from_pkcs8_pem(pem.trim())
        .map_err(|err| format!("not an Ed25519 private key in PKCS#8 PEM form: {}", err))
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// The SHA-256 of `bytes`, in hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// What one build of a release is, as the manifest describes it and the
/// signature covers it (all but `url`, so a release can move to a mirror
/// without being signed again).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// The app identifier (`[app] identifier`).
    pub app: String,
    pub version: String,
    pub target: String,
    pub url: String,
    pub size: u64,
    /// Lower-case hex.
    pub sha256: String,
    /// Base64 of the 64-byte Ed25519 signature.
    pub signature: String,
    pub notes: Option<String>,
}

/// The message a release's signature covers, one `key: value` line each:
///
/// ```text
/// neyuki-update-v1
/// app: com.example.notes
/// version: 1.4.0
/// target: x86_64-linux
/// size: 1048576
/// sha256: <hex>
/// notes-sha256: <hex of the notes, or of nothing when there are none>
/// ```
pub fn signed_message(release: &Release) -> Result<String, String> {
    for (name, value) in [
        ("app", &release.app),
        ("version", &release.version),
        ("target", &release.target),
    ] {
        if value.is_empty() || value.chars().any(char::is_control) {
            return Err(format!(
                "the release {} must be a non-empty single line",
                name
            ));
        }
    }
    Ok(format!(
        "{}\napp: {}\nversion: {}\ntarget: {}\nsize: {}\nsha256: {}\nnotes-sha256: {}\n",
        CONTEXT,
        release.app,
        release.version,
        release.target,
        release.size,
        release.sha256,
        sha256_hex(release.notes.as_deref().unwrap_or("").as_bytes())
    ))
}

/// Signs `release` (all but its `signature`) and returns the signature.
pub fn sign(key: &SigningKey, release: &Release) -> Result<String, String> {
    let message = signed_message(release)?;
    Ok(BASE64.encode(key.sign(message.as_bytes()).to_bytes()))
}

/// Checks the signature of `release` against `key`. Strict verification
/// also refuses the malleable and small-order encodings plain Ed25519
/// lets through.
pub fn verify(key: &VerifyingKey, release: &Release) -> Result<(), String> {
    let bad = || {
        format!(
            "the signature of {} {} for {} does not verify: the update was not signed \
             with this app's key, or it was changed after signing",
            release.app, release.version, release.target
        )
    };
    let bytes = BASE64.decode(release.signature.trim()).map_err(|_| bad())?;
    let signature = Signature::from_slice(&bytes).map_err(|_| bad())?;
    let message = signed_message(release)?;
    key.verify_strict(message.as_bytes(), &signature)
        .map_err(|_| bad())
}

// ---- the manifest -----------------------------------------------------------

/// Reads the release for `target` from a manifest (format below), or
/// `None` when it has no build for that target. Nothing in it is trusted
/// until [`verify`] says so.
///
/// ```json
/// {
///   "format": 1,
///   "app": "com.example.notes",
///   "version": "1.4.0",
///   "notes": "Faster search.",
///   "targets": {
///     "x86_64-linux": {
///       "url": "https://example.com/notes/1.4.0/notes",
///       "size": 1048576,
///       "sha256": "<hex>",
///       "signature": "<base64>"
///     }
///   }
/// }
/// ```
pub fn parse_manifest(text: &[u8], target: &str) -> Result<Option<Release>, String> {
    let bad = |why: &str| format!("the update manifest is not valid: {}", why);
    let value: serde_json::Value =
        serde_json::from_slice(text).map_err(|err| bad(&err.to_string()))?;
    let object = value
        .as_object()
        .ok_or_else(|| bad("it is not a JSON object"))?;
    match object.get("format").and_then(serde_json::Value::as_u64) {
        Some(FORMAT) => {}
        Some(other) => {
            return Err(format!(
                "the update manifest has format {}, which this app cannot read (it reads {})",
                other, FORMAT
            ));
        }
        None => return Err(bad("\"format\" must be the number 1")),
    }
    let string = |object: &serde_json::Map<String, serde_json::Value>, key: &str| {
        object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| bad(&format!("\"{}\" must be a string", key)))
    };
    let app = string(object, "app")?;
    let version = string(object, "version")?;
    Version::parse(&version).map_err(|err| bad(&err))?;
    let notes = match object.get("notes") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(notes)) => Some(notes.clone()),
        Some(_) => return Err(bad("\"notes\" must be a string")),
    };
    let targets = object
        .get("targets")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| bad("\"targets\" must be an object"))?;
    let Some(entry) = targets.get(target) else {
        return Ok(None);
    };
    let entry = entry
        .as_object()
        .ok_or_else(|| bad(&format!("the entry for {} must be an object", target)))?;
    let url = string(entry, "url")?;
    check_url(&url)?;
    let size = entry
        .get("size")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| bad("\"size\" must be a whole number of bytes"))?;
    let sha256 = string(entry, "sha256")?.to_ascii_lowercase();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad("\"sha256\" must be 64 hex digits"));
    }
    let signature = string(entry, "signature")?;
    Ok(Some(Release {
        app,
        version,
        target: target.to_string(),
        url,
        size,
        sha256,
        signature,
        notes,
    }))
}

/// Updates come over HTTPS. Plain HTTP is accepted only to the loopback
/// address, for testing on one machine.
pub fn check_url(url: &str) -> Result<(), String> {
    // The parser the HTTP client uses, so both see the same host.
    if let Ok(uri) = url.parse::<ureq::http::Uri>() {
        let host = uri.host().unwrap_or("");
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        let scheme = uri.scheme_str().unwrap_or("");
        if !host.is_empty()
            && (scheme.eq_ignore_ascii_case("https")
                || (scheme.eq_ignore_ascii_case("http") && loopback))
        {
            return Ok(());
        }
    }
    Err(format!(
        "update URLs must use https:// (plain http:// only to localhost), got `{}`",
        url
    ))
}

/// A timeout given in seconds.
pub fn timeout_from_secs(secs: f64) -> Result<Duration, String> {
    if secs.is_nan() || secs <= 0.0 {
        return Err("timeout must be a positive number of seconds".to_string());
    }
    Ok(Duration::try_from_secs_f64(secs).map_or(MAX_TIMEOUT, |d| {
        d.clamp(Duration::from_millis(1), MAX_TIMEOUT)
    }))
}

// ---- checking ---------------------------------------------------------------

/// Whether the caller may contact a URL: the sandbox's network permission,
/// asked for the first URL and for every redirect.
pub type Allow = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// What `check` compares the published release with.
pub struct CheckConfig {
    pub url: String,
    pub key: VerifyingKey,
    pub app: String,
    pub version: Version,
    pub target: String,
    pub allow_downgrade: bool,
    pub timeout: Duration,
    pub allow: Allow,
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        // The platform TLS library and trust store, as `@neyuki/http` uses.
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::NativeTls)
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        ureq::config::Config::builder()
            .tls_config(tls)
            // `get` follows them itself.
            .max_redirects(0)
            .build()
            .new_agent()
    })
}

/// Where a redirect from `base` to `location` leads.
fn redirect_url(base: &str, location: &str) -> Result<String, String> {
    let bad = || format!("`{}` redirects to an invalid location", base);
    let location = location.split('#').next().unwrap_or(location).trim();
    let base: ureq::http::Uri = base.parse().map_err(|_| bad())?;
    let (Some(scheme), Some(authority)) = (base.scheme_str(), base.authority()) else {
        return Err(bad());
    };
    let absolute = location.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric())
    });
    Ok(if absolute {
        location.to_string()
    } else if location.starts_with("//") {
        format!("{}:{}", scheme, location)
    } else if location.starts_with('/') {
        format!("{}://{}{}", scheme, authority, location)
    } else if location.is_empty() || location.starts_with('?') {
        format!("{}://{}{}{}", scheme, authority, base.path(), location)
    } else {
        let dir = base.path().rfind('/').map_or("/", |i| &base.path()[..=i]);
        format!("{}://{}{}{}", scheme, authority, dir, location)
    })
}

/// Starts a GET whose response head must arrive within `timeout`, and its
/// body within `body_timeout`. Every redirect must pass [`check_url`] and
/// `allow` like the first URL, and none leads from `https://` to `http://`.
fn get(
    url: &str,
    timeout: Duration,
    body_timeout: Option<Duration>,
    allow: &Allow,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let is_https = |url: &str| url.to_ascii_lowercase().starts_with("https://");
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        check_url(&current)?;
        allow(&current)?;
        let request = ureq::http::Request::builder()
            .method("GET")
            .uri(&current)
            .header("cache-control", "no-cache")
            // The signed size and hash are of the file itself.
            .header("accept-encoding", "identity")
            .body(Vec::new())
            .map_err(|err| format!("cannot request `{}`: {}", current, err))?;
        let request = agent()
            .configure_request(request)
            .https_only(is_https(&current))
            .timeout_resolve(Some(timeout))
            .timeout_connect(Some(timeout))
            .timeout_recv_response(Some(timeout))
            .timeout_recv_body(body_timeout)
            .build();
        let response = agent()
            .run(request)
            .map_err(|err| format!("cannot GET `{}`: {}", current, err))?;
        if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
            return Ok(response);
        }
        let location = response
            .headers()
            .get("location")
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| format!("`{}` redirects to an invalid location", current))?;
        let next = redirect_url(&current, location)?;
        if is_https(&current) && !is_https(&next) {
            return Err(format!(
                "refusing the redirect from `{}` to `{}`, which is not https://",
                current, next
            ));
        }
        current = next;
    }
    Err(format!("cannot GET `{}`: too many redirects", url))
}

/// Fetches the manifest and returns the release to install, or `None` when
/// the app is up to date (or the manifest has no build for its target). A
/// release that is not newer is only returned with `allow_downgrade`, and
/// then only when it differs. Fails when the signature does not verify.
pub fn check(config: &CheckConfig) -> Result<Option<(Release, bool)>, String> {
    let response = get(
        &config.url,
        config.timeout,
        Some(config.timeout),
        &config.allow,
    )?;
    let text = response
        .into_body()
        .into_with_config()
        .limit(MAX_MANIFEST)
        .read_to_vec()
        .map_err(|err| format!("cannot read the update manifest `{}`: {}", config.url, err))?;
    let Some(release) = parse_manifest(&text, &config.target)? else {
        return Ok(None);
    };
    if release.app != config.app {
        return Err(format!(
            "the update manifest is for the app '{}', not '{}'",
            release.app, config.app
        ));
    }
    verify(&config.key, &release)?;
    let downgrade = check_version(&release, &config.version, config.allow_downgrade)?;
    Ok(downgrade.map(|downgrade| (release, downgrade)))
}

/// `Some(false)` when `release` is newer than `current`, `Some(true)` when
/// it is older and downgrades are allowed, `None` when there is nothing to
/// do.
fn check_version(
    release: &Release,
    current: &Version,
    allow_downgrade: bool,
) -> Result<Option<bool>, String> {
    let published = Version::parse(&release.version)?;
    Ok(match published.cmp(current) {
        std::cmp::Ordering::Greater => Some(false),
        std::cmp::Ordering::Less if allow_downgrade => Some(true),
        _ => None,
    })
}

/// The app a release is downloaded or installed for. `app` and `target` are
/// `None` when nothing is built in, as under `neyuki run`.
pub struct Installed {
    pub app: Option<String>,
    pub target: Option<String>,
    pub version: Version,
}

/// Refuses to download or install a release for another app or target, or
/// one that is not newer than the installed version, unless downgrades are
/// allowed. [`check`] made sure of this for what it returned, but the release
/// comes back from the script.
pub fn check_applies(
    release: &Release,
    installed: &Installed,
    allow_downgrade: bool,
) -> Result<(), String> {
    for (what, own, theirs) in [
        ("app", &installed.app, &release.app),
        ("target", &installed.target, &release.target),
    ] {
        if let Some(own) = own
            && own != theirs
        {
            return Err(format!(
                "the release is for the {} '{}', not '{}'",
                what, theirs, own
            ));
        }
    }
    if allow_downgrade || Version::parse(&release.version)? > installed.version {
        return Ok(());
    }
    Err(format!(
        "{} {} is not newer than the running {}; pass allowDowngrade to install it anyway",
        release.app, release.version, installed.version
    ))
}

// ---- downloading ------------------------------------------------------------

/// How far a download is.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub received: u64,
    pub total: u64,
    /// The verified file once it is complete, or why it failed.
    pub outcome: Option<Result<PathBuf, String>>,
}

#[derive(Default)]
struct JobState {
    progress: Progress,
    /// When the last bytes arrived, once the response has begun. Until then
    /// the request has timeouts of its own.
    moved: Option<Instant>,
    /// Set when nobody waits for the file any more: the worker deletes it.
    cancelled: bool,
}

struct Job {
    url: String,
    /// How long a transfer may go without receiving anything.
    stall: Duration,
    state: Mutex<JobState>,
    wake: Condvar,
}

impl Job {
    fn state(&self) -> std::sync::MutexGuard<'_, JobState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn jobs() -> std::sync::MutexGuard<'static, HashMap<u64, Arc<Job>>> {
    static JOBS: OnceLock<Mutex<HashMap<u64, Arc<Job>>>> = OnceLock::new();
    JOBS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// The directories [`private_temp_dir`] made, which go away with the one
/// file in them.
fn private_dirs() -> std::sync::MutexGuard<'static, HashSet<PathBuf>> {
    static DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    DIRS.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Deletes the private directory `dir`, if it is one and it is empty.
fn remove_private_dir(dir: &Path) {
    let mut dirs = private_dirs();
    if dirs.contains(dir) && fs::remove_dir(dir).is_ok() {
        dirs.remove(dir);
    }
}

/// Deletes a downloaded file and the private directory made for it.
fn discard(path: &Path) {
    let _ = fs::remove_file(path);
    if let Some(dir) = path.parent() {
        remove_private_dir(dir);
    }
}

/// A name no other process or call uses at the same moment, for temporary
/// files and directories (each is created with `create_new` anyway).
fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(
        "{}-{}-{}",
        std::process::id(),
        nanos,
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A new directory only this user can enter, under the system's temporary
/// directory.
fn private_temp_dir() -> Result<PathBuf, String> {
    let base = std::env::temp_dir();
    for _ in 0..16 {
        let dir = base.join(format!("neyuki-update-{}", unique_suffix()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => {
                private_dirs().insert(dir.clone());
                return Ok(dir);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("cannot create {}: {}", dir.display(), err)),
        }
    }
    Err("cannot create a temporary directory for the update".to_string())
}

/// Creates a file that did not exist in `dir`, named `<stem><unique>`.
fn create_new_in(dir: &Path, stem: &str) -> Result<(PathBuf, File), String> {
    for _ in 0..16 {
        let path = dir.join(format!("{}{}", stem, unique_suffix()));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("cannot create {}: {}", path.display(), err)),
        }
    }
    Err(format!("cannot create a file in {}", dir.display()))
}

/// Starts downloading `release` on a thread of its own into `dir` (a new
/// private temporary directory when `None`) and returns the id `poll` takes.
/// The signature is checked first, and the file's size and SHA-256 as it
/// arrives; a file that fails either is deleted. `timeout` is how long to
/// wait for the response, and for more of it whenever it stops arriving.
pub fn start_download(
    release: Release,
    key: VerifyingKey,
    dir: Option<PathBuf>,
    timeout: Duration,
    allow: Allow,
) -> Result<u64, String> {
    verify(&key, &release)?;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let job = Arc::new(Job {
        url: release.url.clone(),
        stall: timeout,
        state: Mutex::new(JobState {
            progress: Progress {
                total: release.size,
                ..Progress::default()
            },
            ..JobState::default()
        }),
        wake: Condvar::new(),
    });
    jobs().insert(id, job.clone());
    let spawned = std::thread::Builder::new()
        .name("neyuki-update".to_string())
        .spawn(move || {
            let outcome = download(&release, dir, timeout, &allow, &job);
            let mut state = job.state();
            if !state.cancelled {
                state.progress.outcome = Some(outcome);
            } else if let Ok(path) = outcome {
                discard(&path);
            }
            job.wake.notify_all();
        });
    if let Err(err) = spawned {
        jobs().remove(&id);
        return Err(format!("cannot start the download: {}", err));
    }
    Ok(id)
}

/// Waits up to `wait` for download `id` to get past `seen` bytes or to
/// finish, and returns where it is. The caller ends it with [`forget`] once
/// it has taken the outcome, or with [`cancel`].
pub fn poll(id: u64, seen: u64, wait: Duration) -> Result<Progress, String> {
    let job = jobs()
        .get(&id)
        .cloned()
        .ok_or_else(|| "no such download (it already finished)".to_string())?;
    let deadline = Instant::now() + wait;
    let mut state = job.state();
    while state.progress.outcome.is_none() && state.progress.received == seen {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        state = job
            .wake
            .wait_timeout(state, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    if state.progress.outcome.is_none() && state.moved.is_some_and(|at| at.elapsed() >= job.stall) {
        drop(state);
        cancel(id);
        return Err(format!(
            "cannot download `{}`: nothing arrived for {} seconds",
            job.url,
            job.stall.as_secs_f64()
        ));
    }
    Ok(state.progress.clone())
}

/// Drops download `id`, whose outcome the caller has. The file stays.
pub fn forget(id: u64) {
    jobs().remove(&id);
}

/// Ends download `id` and deletes its file, unless [`forget`] came first.
/// The worker notices at the next bytes it receives.
pub fn cancel(id: u64) {
    let Some(job) = jobs().remove(&id) else {
        return;
    };
    let mut state = job.state();
    state.cancelled = true;
    if let Some(Ok(path)) = state.progress.outcome.take() {
        discard(&path);
    }
}

fn download(
    release: &Release,
    dir: Option<PathBuf>,
    timeout: Duration,
    allow: &Allow,
    job: &Job,
) -> Result<PathBuf, String> {
    // The parsed version has no characters that mean something in a path.
    let version = Version::parse(&release.version)?;
    let dir = match dir {
        Some(dir) => dir,
        None => private_temp_dir()?,
    };
    let (path, file) = create_new_in(&dir, &format!(".update-{}-", version))
        .inspect_err(|_| remove_private_dir(&dir))?;
    match stream_to(release, file, &path, timeout, allow, job) {
        Ok(()) => Ok(path),
        Err(err) => {
            discard(&path);
            Err(err)
        }
    }
}

fn stream_to(
    release: &Release,
    mut file: File,
    path: &Path,
    timeout: Duration,
    allow: &Allow,
    job: &Job,
) -> Result<(), String> {
    let response = get(&release.url, timeout, None, allow)?;
    job.state().moved = Some(Instant::now());
    let mut reader = response.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|err| format!("cannot download `{}`: {}", release.url, err))?;
        if n == 0 {
            break;
        }
        received += n as u64;
        if received > release.size {
            return Err(format!(
                "the download from `{}` is larger than the {} bytes its manifest signs",
                release.url, release.size
            ));
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(|err| format!("cannot write {}: {}", path.display(), err))?;
        let mut state = job.state();
        if state.cancelled {
            return Err("the download was cancelled".to_string());
        }
        state.moved = Some(Instant::now());
        state.progress.received = received;
        job.wake.notify_all();
    }
    if received != release.size {
        return Err(format!(
            "the download from `{}` is {} bytes, but its manifest signs {}",
            release.url, received, release.size
        ));
    }
    let actual = hex(&hasher.finalize());
    if actual != release.sha256 {
        return Err(format!(
            "the download from `{}` does not match the SHA-256 its manifest signs \
             (expected {}, got {})",
            release.url, release.sha256, actual
        ));
    }
    file.sync_all()
        .map_err(|err| format!("cannot write {}: {}", path.display(), err))
}

// ---- installing -------------------------------------------------------------

/// Unpacks a `.tar.gz` into an empty directory.
pub type Unpack = dyn Fn(&[u8], &Path) -> Result<(), String>;

/// Exchanges two directories in one atomic step, where the system can.
pub type Exchange = dyn Fn(&Path, &Path) -> std::io::Result<()>;

/// What installing a macOS `.app` takes that this file does not have.
pub struct AppBundles<'a> {
    pub unpack: &'a Unpack,
    pub exchange: &'a Exchange,
}

/// Replaces `target` with the downloaded file `staged` after checking its
/// size, SHA-256 and signature once more, so only the signed bytes are
/// installed even if the file changed since it was downloaded.
///
/// A file `target` is replaced by an atomic rename (on Windows, which
/// cannot replace a running executable, the old file is renamed aside
/// first; see [`replace_file`]). A directory `target` is a macOS `.app`:
/// `staged` is a gzipped tar of its contents, which is unpacked next to it
/// before the two directories are swapped. A `target` that is a symbolic
/// link stays one, and what it points to is replaced. The private directory
/// `staged` was downloaded to is deleted.
pub fn install(
    staged: &Path,
    release: &Release,
    key: &VerifyingKey,
    target: &Path,
    bundles: Option<&AppBundles>,
) -> Result<(), String> {
    verify(key, release)?;
    let missing = |err: std::io::Error| format!("cannot replace {}: {}", target.display(), err);
    let resolved = if fs::symlink_metadata(target).map_err(missing)?.is_symlink() {
        fs::canonicalize(target).map_err(missing)?
    } else {
        target.to_path_buf()
    };
    if resolved.is_dir() {
        let bundles = bundles.ok_or_else(|| {
            format!(
                "{} is a directory, and this runtime only installs single-file updates",
                target.display()
            )
        })?;
        install_dir(staged, release, &resolved, bundles)?;
    } else {
        install_file(staged, release, &resolved)?;
    }
    sync_dir(&parent_of(&resolved)?);
    let private = staged
        .parent()
        .is_some_and(|dir| private_dirs().contains(dir));
    if private {
        discard(staged);
    }
    Ok(())
}

fn install_file(staged: &Path, release: &Release, target: &Path) -> Result<(), String> {
    let parent = parent_of(target)?;
    let name = file_name_of(target)?;
    let mut source =
        File::open(staged).map_err(|err| format!("cannot read {}: {}", staged.display(), err))?;
    let (fresh, mut out) = create_new_in(&parent, &format!(".{}{}", name, NEW_INFIX))?;
    // Held until the rename, so the `cleanup` of another instance leaves the
    // file alone. File systems without locks go without.
    let _ = out.lock();
    let copied = (|| {
        let mut hasher = Sha256::new();
        let mut size = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = source
                .read(&mut buf)
                .map_err(|err| format!("cannot read {}: {}", staged.display(), err))?;
            if n == 0 {
                break;
            }
            size += n as u64;
            if size > release.size {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n])
                .map_err(|err| format!("cannot write {}: {}", fresh.display(), err))?;
        }
        check_bytes(release, size, &hex(&hasher.finalize()))?;
        copy_permissions(target, &fresh)?;
        out.sync_all()
            .map_err(|err| format!("cannot write {}: {}", fresh.display(), err))
    })();
    copied
        .and_then(|()| replace_file(&fresh, target))
        .inspect_err(|_| {
            let _ = fs::remove_file(&fresh);
        })
}

fn install_dir(
    staged: &Path,
    release: &Release,
    target: &Path,
    bundles: &AppBundles,
) -> Result<(), String> {
    let parent = parent_of(target)?;
    let name = file_name_of(target)?;
    let mut bytes = Vec::new();
    File::open(staged)
        .and_then(|file| {
            file.take(release.size.saturating_add(1))
                .read_to_end(&mut bytes)
        })
        .map_err(|err| format!("cannot read {}: {}", staged.display(), err))?;
    check_bytes(release, bytes.len() as u64, &sha256_hex(&bytes))?;
    if !bytes.starts_with(&[0x1f, 0x8b]) {
        return Err(format!(
            "the update for {} must be a .tar.gz of the app bundle",
            target.display()
        ));
    }
    let fresh = parent.join(format!(".{}{}{}", name, NEW_INFIX, unique_suffix()));
    fs::create_dir(&fresh).map_err(|err| format!("cannot create {}: {}", fresh.display(), err))?;
    // As in `install_file`. Windows, which has no `.app`, cannot open one.
    let lock = File::open(&fresh);
    if let Ok(lock) = &lock {
        let _ = lock.lock();
    }
    (bundles.unpack)(&bytes, &fresh)
        .and_then(|()| mark_executables(&fresh))
        .and_then(|()| {
            sync_tree(&fresh).map_err(|err| format!("cannot write {}: {}", fresh.display(), err))
        })
        .and_then(|()| swap_dirs(&fresh, target, bundles.exchange))
        .inspect_err(|_| remove_path(&fresh))
}

/// Writes what is in the directory `dir` through to the disk, so that a power
/// cut after the swap does not leave empty files.
fn sync_tree(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_tree(&entry.path())?;
        } else if cfg!(unix) {
            File::open(entry.path())?.sync_all()?;
        }
    }
    sync_dir(dir);
    Ok(())
}

/// Writes the names in `dir` through to the disk, where a directory can be
/// opened for that.
fn sync_dir(dir: &Path) {
    if cfg!(unix)
        && let Ok(dir) = File::open(dir)
    {
        let _ = dir.sync_all();
    }
}

fn check_bytes(release: &Release, size: u64, sha256: &str) -> Result<(), String> {
    if size != release.size || sha256 != release.sha256 {
        return Err(format!(
            "the downloaded update no longer matches the size and SHA-256 its manifest signs \
             (expected {} bytes with SHA-256 {}, got {} bytes with {})",
            release.size, release.sha256, size, sha256
        ));
    }
    Ok(())
}

fn parent_of(path: &Path) -> Result<PathBuf, String> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Ok(parent.to_path_buf()),
        Some(_) => Ok(PathBuf::from(".")),
        None => Err(format!("cannot replace {}", path.display())),
    }
}

fn file_name_of(path: &Path) -> Result<String, String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| format!("cannot replace {}", path.display()))
}

/// Gives `fresh` the permissions of the file it replaces, without the
/// set-user-ID, set-group-ID and sticky bits.
fn copy_permissions(target: &Path, fresh: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(target)
            .map(|m| m.permissions().mode() & 0o777)
            .and_then(|mode| fs::set_permissions(fresh, fs::Permissions::from_mode(mode)))
            .map_err(|err| format!("cannot set the mode of {}: {}", fresh.display(), err))?;
    }
    #[cfg(not(unix))]
    let _ = (target, fresh);
    Ok(())
}

/// Marks the files in an unpacked `.app`'s `Contents/MacOS` executable,
/// as the archive format does not keep modes.
fn mark_executables(app: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = app.join("Contents").join("MacOS");
        let entries = fs::read_dir(&dir).map_err(|err| {
            format!(
                "the app bundle update has no Contents/MacOS ({}: {})",
                dir.display(),
                err
            )
        })?;
        let mut found = false;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                found = true;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                    .map_err(|err| format!("cannot make {} executable: {}", path.display(), err))?;
            }
        }
        if !found {
            return Err("the app bundle update has no executable in Contents/MacOS".to_string());
        }
    }
    #[cfg(not(unix))]
    let _ = app;
    Ok(())
}

/// A free name beside `target` for the version an update replaces, which
/// `cleanup` finds: `<name>.update-old`, or that with a suffix when there is
/// one already that cannot be deleted because it still runs.
fn free_old_path(target: &Path) -> Result<PathBuf, String> {
    let parent = parent_of(target)?;
    let old = format!("{}{}", file_name_of(target)?, OLD_SUFFIX);
    let path = parent.join(&old);
    remove_path(&path);
    if fs::symlink_metadata(&path).is_err() {
        return Ok(path);
    }
    Ok(parent.join(format!("{}-{}", old, unique_suffix())))
}

/// Moves `fresh` over `target` with one atomic rename. Unix allows that for a
/// running executable; Windows does not, so there the old file is moved
/// aside first.
pub fn replace_file(fresh: &Path, target: &Path) -> Result<(), String> {
    match fs::rename(fresh, target) {
        Ok(()) => Ok(()),
        Err(_) if cfg!(windows) => replace_aside(fresh, target),
        Err(err) => Err(cannot_replace(target, err)),
    }
}

fn cannot_replace(target: &Path, err: std::io::Error) -> String {
    format!(
        "cannot replace {}: {} (is the app installed where this user can write?)",
        target.display(),
        err
    )
}

/// Puts `fresh` in the place of `target` in two steps, for what cannot be
/// replaced in one: `target` moves aside to `<name>.update-old`, `fresh` takes
/// its name (the old one comes back if that fails), and the old one is
/// deleted, now or by a later `cleanup`. A machine that stops between the
/// steps is left with the old version under that name only.
fn replace_aside(fresh: &Path, target: &Path) -> Result<(), String> {
    let aside = free_old_path(target)?;
    fs::rename(target, &aside).map_err(|err| cannot_replace(target, err))?;
    if let Err(err) = fs::rename(fresh, target) {
        let _ = fs::rename(&aside, target);
        return Err(cannot_replace(target, err));
    }
    // Fails on Windows while the old executable still runs.
    remove_path(&aside);
    Ok(())
}

/// Puts the directory `fresh` in the place of `target` and deletes the old
/// one, in one step with `exchange` or else in two. A running app keeps the
/// files it has open.
fn swap_dirs(fresh: &Path, target: &Path, exchange: &Exchange) -> Result<(), String> {
    if exchange(fresh, target).is_ok() {
        // The old version is where the new one was.
        remove_path(fresh);
        return Ok(());
    }
    replace_aside(fresh, target)
}

fn remove_path(path: &Path) {
    let _ = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
}

/// Whether another install is writing `path` right now (see `install_file`).
fn is_locked(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
}

/// Deletes what an earlier update left next to `target`: the old version
/// that Windows could not delete while it ran, and the files of an install
/// that was interrupted. Errors are ignored; the next start tries again.
pub fn cleanup(target: &Path) {
    let target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let (Ok(parent), Ok(name)) = (parent_of(&target), file_name_of(&target)) else {
        return;
    };
    let old = format!("{}{}", name, OLD_SUFFIX);
    let older = format!("{}-", old);
    let new = format!(".{}{}", name, NEW_INFIX);
    let Ok(entries) = fs::read_dir(&parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == old || name.starts_with(&older) || name.starts_with(&new) {
            let path = entry.path();
            if !is_locked(&path) {
                remove_path(&path);
            }
        }
    }
}

/// Starts `exe` with `args` in place of this process: on Unix the process
/// becomes it (same id, same terminal), on Windows it starts and this one
/// exits. Returns only when that fails.
pub fn relaunch(exe: &Path, args: &[String]) -> String {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    let mut command = std::process::Command::new(exe);
    command.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = command.exec();
        format!("cannot restart {}: {}", exe.display(), err)
    }
    #[cfg(not(unix))]
    match command.spawn() {
        Ok(_) => std::process::exit(0),
        Err(err) => format!("cannot restart {}: {}", exe.display(), err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn release(payload: &[u8]) -> Release {
        Release {
            app: "com.example.notes".to_string(),
            version: "1.4.0".to_string(),
            target: "x86_64-linux".to_string(),
            url: "https://example.com/notes".to_string(),
            size: payload.len() as u64,
            sha256: sha256_hex(payload),
            signature: String::new(),
            notes: Some("Faster search.".to_string()),
        }
    }

    fn signed(payload: &[u8], signer: &SigningKey) -> Release {
        let mut release = release(payload);
        release.signature = sign(signer, &release).unwrap();
        release
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("neyuki-updater-{}-{}", name, unique_suffix()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn versions_follow_semver_precedence() {
        let v = |s: &str| Version::parse(s).unwrap();
        assert!(v("1.0.0") < v("1.0.1"));
        assert!(v("1.9.0") < v("1.10.0"));
        assert!(v("1.0.0-alpha") < v("1.0.0"));
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-alpha.beta"));
        assert!(v("1.0.0-beta.2") < v("1.0.0-beta.11"));
        assert!(v("1.0.0-rc.1") < v("1.0.0"));
        assert_eq!(v("v2.1.0+build.5"), v("2.1.0"));
        assert_eq!(v("2.0.0-rc.1").to_string(), "2.0.0-rc.1");
        // Numbers beyond 64 bits still compare as numbers.
        assert!(v("1.0.0-9") < v("1.0.0-100000000000000000000"));
        for bad in [
            "1.0",
            "1.0.0.0",
            "1.0.0-01",
            "1.0.0+",
            "1.0.0+/../../x",
            "1.0.0+a b",
            "01.0.0",
            "1.x.0",
            "1.0.0-",
            "1.0.0-a..b",
            "",
        ] {
            assert!(Version::parse(bad).is_err(), "{}", bad);
        }
    }

    #[test]
    fn signatures_verify_and_bind_every_field() {
        let signer = key(7);
        let public = signer.verifying_key();
        let good = signed(b"payload", &signer);
        verify(&public, &good).unwrap();

        let tamper: [fn(&mut Release); 7] = [
            |r| r.app = "com.example.other".to_string(),
            |r| r.version = "9.9.9".to_string(),
            |r| r.target = "x86_64-windows".to_string(),
            |r| r.size += 1,
            |r| r.sha256 = sha256_hex(b"other"),
            |r| r.notes = Some("Download this instead.".to_string()),
            |r| r.notes = None,
        ];
        for change in tamper {
            let mut release = good.clone();
            change(&mut release);
            let err = verify(&public, &release).unwrap_err();
            assert!(err.contains("does not verify"), "{}", err);
        }
        // The URL is not signed, so a release can move to a mirror.
        let mut moved = good.clone();
        moved.url = "https://mirror.example.org/notes".to_string();
        verify(&public, &moved).unwrap();

        // Another key, or garbage, does not verify.
        assert!(verify(&key(8).verifying_key(), &good).is_err());
        let mut garbage = good.clone();
        garbage.signature = "not base64!".to_string();
        assert!(verify(&public, &garbage).is_err());
        garbage.signature = BASE64.encode([0u8; 64]);
        assert!(verify(&public, &garbage).is_err());

        // A field with a line break cannot forge another line.
        let mut split = good;
        split.version = "1.4.0\ntarget: x".to_string();
        assert!(signed_message(&split).is_err());
    }

    #[test]
    fn keys_read_in_both_forms() {
        use ed25519_dalek::pkcs8::{EncodePrivateKey, EncodePublicKey};
        use pkcs8::LineEnding;
        let signer = key(3);
        let public = signer.verifying_key();
        let text = public_key_text(&public);
        assert_eq!(parse_public_key(&text).unwrap(), public);
        let pem = public.to_public_key_pem(LineEnding::LF).unwrap();
        assert_eq!(parse_public_key(&pem).unwrap(), public);
        let private = signer.to_pkcs8_pem(LineEnding::LF).unwrap();
        assert_eq!(parse_private_key(&private).unwrap().verifying_key(), public);
        assert!(parse_public_key("abc").is_err());
        assert!(parse_public_key(&BASE64.encode([1u8; 31])).is_err());
        assert!(parse_private_key(&pem).is_err());
    }

    #[test]
    fn manifests_are_read_and_checked() {
        let signer = key(1);
        let r = signed(b"x", &signer);
        let json = serde_json::json!({
            "format": 1,
            "app": r.app,
            "version": r.version,
            "notes": r.notes,
            "targets": { "x86_64-linux": {
                "url": r.url, "size": r.size, "sha256": r.sha256.to_uppercase(), "signature": r.signature,
            }},
        })
        .to_string();
        let parsed = parse_manifest(json.as_bytes(), "x86_64-linux")
            .unwrap()
            .unwrap();
        assert_eq!(parsed, r);
        verify(&signer.verifying_key(), &parsed).unwrap();
        assert_eq!(
            parse_manifest(json.as_bytes(), "aarch64-macos").unwrap(),
            None
        );

        let broken = [
            ("not json", "not valid"),
            ("[]", "not a JSON object"),
            (r#"{"format":2}"#, "format 2"),
            (
                r#"{"format":1,"app":"a","version":"one","targets":{}}"#,
                "version",
            ),
            (
                r#"{"format":1,"app":"a","version":"1.0.0","targets":{"t":{"url":"http://example.com/x","size":1,"sha256":"00","signature":""}}}"#,
                "https://",
            ),
            (
                r#"{"format":1,"app":"a","version":"1.0.0","targets":{"t":{"url":"https://e/x","size":-1,"sha256":"00","signature":""}}}"#,
                "size",
            ),
            (
                r#"{"format":1,"app":"a","version":"1.0.0","targets":{"t":{"url":"https://e/x","size":1,"sha256":"00","signature":""}}}"#,
                "sha256",
            ),
        ];
        for (text, needle) in broken {
            let err = parse_manifest(text.as_bytes(), "t").unwrap_err();
            assert!(err.contains(needle), "{}: {}", text, err);
        }
    }

    #[test]
    fn urls_must_be_https_except_to_loopback() {
        for ok in [
            "https://example.com/latest.json",
            "http://127.0.0.1:17080/latest.json",
            "http://localhost/x",
            "http://[::1]:17080/x",
        ] {
            check_url(ok).unwrap();
        }
        for bad in [
            "http://example.com/x",
            "http://127.0.0.1.example.com/x",
            "http://localhost.example.com/x",
            "ftp://example.com/x",
            "file:///etc/passwd",
            "http://127.0.0.1@example.com/x",
            "http://localhost:80@example.com/x",
            "https://",
            "https:///x",
            "example.com/x",
        ] {
            assert!(check_url(bad).is_err(), "{}", bad);
        }
    }

    #[test]
    fn redirects_resolve_against_the_url_they_came_from() {
        let base = "https://example.com:8443/a/latest.json?x=1";
        for (location, expected) in [
            ("https://cdn.example.org/f#top", "https://cdn.example.org/f"),
            ("http://example.com/f", "http://example.com/f"),
            ("//cdn.example.org/f", "https://cdn.example.org/f"),
            ("/b/f?y=2", "https://example.com:8443/b/f?y=2"),
            ("f", "https://example.com:8443/a/f"),
            ("f?u=http://x/", "https://example.com:8443/a/f?u=http://x/"),
            ("?z=3", "https://example.com:8443/a/latest.json?z=3"),
        ] {
            assert_eq!(redirect_url(base, location).unwrap(), expected);
        }
    }

    #[test]
    fn timeouts_are_bounded() {
        assert_eq!(timeout_from_secs(2.5).unwrap(), Duration::from_millis(2500));
        assert_eq!(timeout_from_secs(1e300).unwrap(), MAX_TIMEOUT);
        assert_eq!(timeout_from_secs(f64::INFINITY).unwrap(), MAX_TIMEOUT);
        assert!(!timeout_from_secs(1e-300).unwrap().is_zero());
        for bad in [0.0, -1.0, f64::NAN] {
            assert!(timeout_from_secs(bad).is_err());
        }
    }

    #[test]
    fn downgrades_need_permission() {
        let r = release(b"x");
        let v = |s: &str| Version::parse(s).unwrap();
        assert_eq!(check_version(&r, &v("1.3.9"), false).unwrap(), Some(false));
        assert_eq!(check_version(&r, &v("1.4.0"), false).unwrap(), None);
        assert_eq!(check_version(&r, &v("1.4.0"), true).unwrap(), None);
        assert_eq!(check_version(&r, &v("1.5.0"), false).unwrap(), None);
        assert_eq!(check_version(&r, &v("1.5.0"), true).unwrap(), Some(true));
        let on = |version: &str| Installed {
            app: Some("com.example.notes".to_string()),
            target: Some("x86_64-linux".to_string()),
            version: v(version),
        };
        assert!(check_applies(&r, &on("1.5.0"), false).is_err());
        assert!(check_applies(&r, &on("1.4.0"), false).is_err());
        check_applies(&r, &on("1.5.0"), true).unwrap();
        check_applies(&r, &on("1.3.0"), false).unwrap();
        // A release of another app or target is refused in any version.
        for change in [
            (|i| i.app = Some("com.example.other".to_string())) as fn(&mut Installed),
            |i| i.target = Some("aarch64-macos".to_string()),
        ] {
            let mut installed = on("1.3.0");
            change(&mut installed);
            let err = check_applies(&r, &installed, true).unwrap_err();
            assert!(err.contains("the release is for the"), "{}", err);
        }
    }

    #[test]
    fn install_replaces_a_file_only_with_the_signed_bytes() {
        let dir = temp_dir("install");
        let signer = key(5);
        let public = signer.verifying_key();
        let target = dir.join("app");
        fs::write(&target, b"old version").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&target, fs::Permissions::from_mode(0o4751)).unwrap();
        }
        // The running app keeps the old file open; it must not be disturbed.
        let mut running = File::open(&target).unwrap();

        let staged = dir.join("staged");
        fs::write(&staged, b"new version").unwrap();
        let good = signed(b"new version", &signer);

        // A file changed after download, a bad signature and another key are
        // all refused, and the target stays as it was.
        fs::write(&staged, b"evil version").unwrap();
        assert!(
            install(&staged, &good, &public, &target, None)
                .unwrap_err()
                .contains("no longer matches")
        );
        fs::write(&staged, b"new version").unwrap();
        let mut forged = good.clone();
        forged.signature = signed(b"other", &signer).signature;
        assert!(install(&staged, &forged, &public, &target, None).is_err());
        assert!(install(&staged, &good, &key(6).verifying_key(), &target, None).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"old version");

        install(&staged, &good, &public, &target, None).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new version");
        let mut old = String::new();
        running.read_to_string(&mut old).unwrap();
        assert_eq!(old, "old version");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o7777, 0o751, "the mode is kept, but not setuid");
        }
        // Nothing is left beside it once the old file is gone.
        drop(running);
        cleanup(&target);
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["app", "staged"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn replacing_and_cleanup_handle_leftovers() {
        let dir = temp_dir("replace");
        let target = dir.join("app.exe");
        fs::write(&target, b"v1").unwrap();
        // What an interrupted earlier update would leave.
        fs::write(dir.join("app.exe.update-old"), b"v0").unwrap();
        fs::write(dir.join("app.exe.update-old-12-3"), b"v0").unwrap();
        fs::write(dir.join(format!(".app.exe{}123", NEW_INFIX)), b"partial").unwrap();
        fs::write(dir.join("other.txt"), b"keep").unwrap();
        fs::write(dir.join("app.exe.update-older"), b"keep").unwrap();
        let fresh = dir.join("fresh");
        fs::write(&fresh, b"v2").unwrap();
        replace_file(&fresh, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v2");
        // The two steps Windows needs while the app runs.
        fs::write(&fresh, b"v3").unwrap();
        replace_aside(&fresh, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"v3");
        assert!(!fresh.exists());
        // When the second step fails, the first is undone.
        assert!(replace_aside(&fresh, &target).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"v3");
        cleanup(&target);
        assert_eq!(
            names_in(&dir),
            ["app.exe", "app.exe.update-older", "other.txt"]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_leaves_a_running_install_alone() {
        let dir = temp_dir("locked");
        let target = dir.join("app");
        fs::write(&target, b"v1").unwrap();
        let (fresh, file) = create_new_in(&dir, &format!(".app{}", NEW_INFIX)).unwrap();
        file.lock().unwrap();
        cleanup(&target);
        assert!(fresh.exists());
        drop(file);
        cleanup(&target);
        assert!(!fresh.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_app_is_replaced_where_it_is() {
        let dir = temp_dir("symlink");
        fs::create_dir(dir.join("opt")).unwrap();
        let real = dir.join("opt").join("app");
        fs::write(&real, b"old").unwrap();
        let link = dir.join("app");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let staged = dir.join("staged");
        fs::write(&staged, b"new").unwrap();
        let signer = key(4);
        let release = signed(b"new", &signer);
        install(&staged, &release, &signer.verifying_key(), &link, None).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"new");
        let missing = dir.join("missing");
        assert!(install(&staged, &release, &signer.verifying_key(), &missing, None).is_err());
        assert!(!missing.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn app_bundles_are_swapped_whole() {
        let dir = temp_dir("bundle");
        let app = dir.join("Notes.app");
        fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        fs::write(app.join("Contents/MacOS/notes"), b"old").unwrap();
        fs::write(app.join("Contents/old-only.txt"), b"gone").unwrap();
        // The "archive" is a gzip header followed by the new file's contents;
        // the unpacker stands in for the real tar reader.
        let archive = [&[0x1f, 0x8b][..], b"new"].concat();
        let staged = dir.join("staged");
        fs::write(&staged, &archive).unwrap();
        let signer = key(9);
        let release = signed(&archive, &signer);
        let unpack = |bytes: &[u8], dest: &Path| -> Result<(), String> {
            fs::create_dir_all(dest.join("Contents/MacOS")).map_err(|e| e.to_string())?;
            fs::write(dest.join("Contents/MacOS/notes"), &bytes[2..]).map_err(|e| e.to_string())
        };
        let public = signer.verifying_key();
        assert!(install(&staged, &release, &public, &app, None).is_err());
        // Without an atomic exchange the swap takes two steps.
        let no_exchange =
            |_: &Path, _: &Path| Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        // An archive without an executable is refused, and the app stays.
        let nothing = |_: &[u8], _: &Path| Ok(());
        let empty = AppBundles {
            unpack: &nothing,
            exchange: &no_exchange,
        };
        if cfg!(unix) {
            assert!(install(&staged, &release, &public, &app, Some(&empty)).is_err());
            assert_eq!(fs::read(app.join("Contents/MacOS/notes")).unwrap(), b"old");
            assert_eq!(names_in(&dir), ["Notes.app", "staged"]);
        }
        let bundles = AppBundles {
            unpack: &unpack,
            exchange: &no_exchange,
        };
        install(&staged, &release, &public, &app, Some(&bundles)).unwrap();
        assert_eq!(fs::read(app.join("Contents/MacOS/notes")).unwrap(), b"new");
        assert!(!app.join("Contents/old-only.txt").exists());
        let leftovers = fs::read_dir(&dir).unwrap().count();
        assert_eq!(leftovers, 2, "only Notes.app and the staged file remain");
        let _ = fs::remove_dir_all(&dir);
    }
}
