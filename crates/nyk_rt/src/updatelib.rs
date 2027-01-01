//! The natives under `@neyuki/update` (`lib/update.nyk`), ported from the
//! VM's `src/vm/libs/update.rs` on the same `src/app/updater.rs`.
//!
//! A native executable is always the app itself, so an update replaces
//! `std::env::current_exe()`. What `[app.update]` says (and the version and
//! identifier) reaches it through `__nyk_app_meta`, which the generated
//! `main` calls before the entry script runs. `neyuki build --native` makes
//! no macOS `.app` bundles, so only single-file updates are installed here.

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::args::{arg, bool_arg, int_arg, number_arg, set_field, table_of, text, text_arg};
use crate::updater::{self, Installed, Release, Version};
use crate::{NykVal, TAG_NIL, Table, background};

type Res = Result<Vec<NykVal>, String>;

fn app_meta() -> &'static Mutex<BTreeMap<String, String>> {
    static META: OnceLock<Mutex<BTreeMap<String, String>>> = OnceLock::new();
    META.get_or_init(Default::default)
}

/// Records one app metadata entry (`version`, `identifier`, `update.url`,
/// `update.pubkey`). The generated `main` calls it for each before the entry
/// script runs.
///
/// # Safety
///
/// `key` and `value` must be NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn __nyk_app_meta(key: *const c_char, value: *const c_char) {
    // SAFETY: guaranteed by the caller.
    let key = unsafe { CStr::from_ptr(key) }
        .to_string_lossy()
        .into_owned();
    // SAFETY: guaranteed by the caller.
    let value = unsafe { CStr::from_ptr(value) }
        .to_string_lossy()
        .into_owned();
    app_meta()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, value);
}

fn meta(key: &str) -> Option<String> {
    app_meta()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(key)
        .cloned()
}

/// This executable. The path is looked up once, when the module loads:
/// after an update replaced the file, Linux names it `<path> (deleted)`.
fn own_exe() -> Result<PathBuf, String> {
    static EXE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    EXE.get_or_init(|| {
        std::env::current_exe().map_err(|err| format!("cannot find this executable: {}", err))
    })
    .clone()
}

fn is_nil(args: &[NykVal], index: usize) -> bool {
    arg(args, index).tag == TAG_NIL
}

fn opt_text_arg(args: &[NykVal], index: usize, name: &str) -> Result<Option<String>, String> {
    if is_nil(args, index) {
        Ok(None)
    } else {
        text_arg(args, index, name).map(Some)
    }
}

fn timeout_arg(args: &[NykVal], index: usize) -> Result<Duration, String> {
    if is_nil(args, index) {
        return Ok(updater::DEFAULT_TIMEOUT);
    }
    updater::timeout_from_secs(number_arg(args, index, "timeout")?)
}

/// `__update_config()`: what the app was built with (see `update.config`).
pub(crate) fn config(_args: &[NykVal]) -> Res {
    let mut table = Table::default();
    for (field, key) in [
        (c"url", "update.url"),
        (c"pubkey", "update.pubkey"),
        (c"app", "identifier"),
        (c"version", "version"),
    ] {
        if let Some(value) = meta(key) {
            set_field(&mut table, field, text(value.as_bytes()));
        }
    }
    set_field(
        &mut table,
        c"target",
        text(updater::current_target().as_bytes()),
    );
    set_field(&mut table, c"built", NykVal::bool(true));
    table.frozen = true;
    Ok(vec![table_of(table)])
}

/// The release fields `lib/update.nyk` passes first: app, version, target,
/// url, size, sha256, signature and notes.
fn release_args(args: &[NykVal]) -> Result<Release, String> {
    let size = int_arg(args, 4, "release.size")?;
    Ok(Release {
        app: text_arg(args, 0, "release.app")?,
        version: text_arg(args, 1, "release.version")?,
        target: text_arg(args, 2, "release.target")?,
        url: text_arg(args, 3, "release.url")?,
        size: u64::try_from(size).map_err(|_| "release.size must not be negative".to_string())?,
        sha256: text_arg(args, 5, "release.sha256")?.to_ascii_lowercase(),
        signature: text_arg(args, 6, "release.signature")?,
        notes: opt_text_arg(args, 7, "release.notes")?,
    })
}

fn int(value: u64) -> NykVal {
    NykVal::int(i64::try_from(value).unwrap_or(i64::MAX))
}

fn release_value(release: Release, downgrade: bool) -> NykVal {
    let mut table = Table::default();
    set_field(&mut table, c"app", text(release.app.as_bytes()));
    set_field(&mut table, c"version", text(release.version.as_bytes()));
    set_field(&mut table, c"target", text(release.target.as_bytes()));
    set_field(&mut table, c"url", text(release.url.as_bytes()));
    set_field(&mut table, c"size", int(release.size));
    set_field(&mut table, c"sha256", text(release.sha256.as_bytes()));
    set_field(&mut table, c"signature", text(release.signature.as_bytes()));
    if let Some(notes) = &release.notes {
        set_field(&mut table, c"notes", text(notes.as_bytes()));
    }
    set_field(&mut table, c"downgrade", NykVal::bool(downgrade));
    table_of(table)
}

/// Native builds have no sandbox, so every URL is allowed.
fn allow() -> updater::Allow {
    Arc::new(|_| Ok(()))
}

/// `__update_check(url, pubkey, app, version, target, allowDowngrade,
/// timeout?)`: the newer release, or nil.
pub(crate) fn check(args: &[NykVal]) -> Res {
    let config = updater::CheckConfig {
        url: text_arg(args, 0, "url")?,
        key: updater::parse_public_key(&text_arg(args, 1, "pubkey")?)?,
        app: text_arg(args, 2, "app")?,
        version: Version::parse(&text_arg(args, 3, "version")?)?,
        target: text_arg(args, 4, "target")?,
        allow_downgrade: bool_arg(args, 5, "allowDowngrade")?,
        timeout: timeout_arg(args, 6)?,
        allow: allow(),
    };
    updater::check_url(&config.url)?;
    background::run(
        move || updater::check(&config),
        |found| {
            Ok(vec![match found {
                Some((release, downgrade)) => release_value(release, downgrade),
                None => NykVal::NIL,
            }])
        },
    )
}

/// The release arguments and the key to verify them with, after the checks
/// of the VM's `applicable_release`.
fn applicable_release(args: &[NykVal]) -> Result<(Release, updater::PublicKey), String> {
    let release = release_args(args)?;
    let key = updater::parse_public_key(&text_arg(args, 8, "release.pubkey")?)?;
    let app = meta("identifier");
    let installed = Installed {
        target: app.is_some().then(updater::current_target),
        app,
        version: Version::parse(&text_arg(args, 9, "release.current")?)?,
    };
    updater::check_applies(&release, &installed, bool_arg(args, 10, "allowDowngrade")?)?;
    Ok((release, key))
}

/// `__update_download(<release>, pubkey, current, allowDowngrade, dir?,
/// timeout?)`: starts the download and returns its id for `__update_poll`.
pub(crate) fn download(args: &[NykVal]) -> Res {
    let (release, key) = applicable_release(args)?;
    let dir = opt_text_arg(args, 11, "dir")?.map(PathBuf::from);
    let timeout = timeout_arg(args, 12)?;
    updater::check_url(&release.url)?;
    let id = updater::start_download(release, key, dir, timeout, allow())?;
    Ok(vec![int(id)])
}

/// How long one `__update_poll` waits for progress before it reports anyway.
const POLL_WAIT: Duration = Duration::from_millis(100);

/// `__update_poll(id, seen)`: `received, total, path`, path once complete.
pub(crate) fn poll(args: &[NykVal]) -> Res {
    let id = u64::try_from(int_arg(args, 0, "id")?).map_err(|_| "bad download id".to_string())?;
    // A negative count (the first call) returns at once.
    let seen = u64::try_from(int_arg(args, 1, "seen")?).unwrap_or(u64::MAX);
    background::run(
        move || updater::poll(id, seen, POLL_WAIT),
        move |progress| {
            // From here on the file is the program's.
            if progress.outcome.is_some() {
                updater::forget(id);
            }
            let path = match progress.outcome {
                Some(Ok(path)) => text(path.to_string_lossy().as_bytes()),
                Some(Err(err)) => return Err(err),
                None => NykVal::NIL,
            };
            Ok(vec![int(progress.received), int(progress.total), path])
        },
    )
}

/// `__update_cancel(id)`: ends download `id` and deletes its file, unless
/// `__update_poll` has returned its outcome.
pub(crate) fn cancel(args: &[NykVal]) -> Res {
    if let Ok(id) = u64::try_from(int_arg(args, 0, "id")?) {
        updater::cancel(id);
    }
    Ok(Vec::new())
}

/// `__update_install(<release>, pubkey, current, allowDowngrade, path,
/// exe?)`: replaces `exe` (default: this executable) with the verified file.
pub(crate) fn install(args: &[NykVal]) -> Res {
    let (release, key) = applicable_release(args)?;
    let staged = PathBuf::from(text_arg(args, 11, "path")?);
    let target = match opt_text_arg(args, 12, "exe")? {
        Some(exe) => PathBuf::from(exe),
        None => own_exe()?,
    };
    background::run(
        move || {
            updater::install(&staged, &release, &key, &target, None)?;
            Ok(target)
        },
        |replaced| Ok(vec![text(replaced.to_string_lossy().as_bytes())]),
    )
}

/// `__update_restart(exe?, args...)`: starts the app again and exits.
pub(crate) fn restart(args: &[NykVal]) -> Res {
    let mut forwarded = Vec::new();
    for i in 1..args.len() {
        forwarded.push(text_arg(args, i, "args")?);
    }
    let exe = match opt_text_arg(args, 0, "exe")? {
        Some(exe) => PathBuf::from(exe),
        None => own_exe()?,
    };
    crate::flush_all();
    Err(updater::relaunch(&exe, &forwarded))
}

/// `__update_cleanup()`: removes what an earlier update left beside the app.
pub(crate) fn cleanup(_args: &[NykVal]) -> Res {
    if let Ok(exe) = own_exe() {
        updater::cleanup(&exe);
    }
    Ok(Vec::new())
}
