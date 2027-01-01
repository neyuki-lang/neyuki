//! The natives under `@neyuki/update` (`lib/update.nyk`): checking for,
//! downloading and installing signed updates of a built app. The work is in
//! `crate::app::updater`, which the native runtime shares; this file reads
//! arguments, checks permissions and finds what the running app is.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::app::updater::{self, Installed, Release, Version};
use crate::vm::libs::args::{bool_arg, frozen, int_arg, str_arg};
use crate::vm::machine::VM;
use crate::vm::value::{NativeDef, Value, VmTable};

pub(crate) const NATIVES: &[NativeDef] = &[
    NativeDef {
        name: "__update_config",
        func: builtin_config,
    },
    NativeDef {
        name: "__update_check",
        func: builtin_check,
    },
    NativeDef {
        name: "__update_download",
        func: builtin_download,
    },
    NativeDef {
        name: "__update_poll",
        func: builtin_poll,
    },
    NativeDef {
        name: "__update_cancel",
        func: builtin_cancel,
    },
    NativeDef {
        name: "__update_install",
        func: builtin_install,
    },
    NativeDef {
        name: "__update_restart",
        func: builtin_restart,
    },
    NativeDef {
        name: "__update_cleanup",
        func: builtin_cleanup,
    },
];

/// What an update of the running app replaces.
enum AppFile {
    /// An executable with the bundle appended.
    Executable(PathBuf),
    /// A macOS `.app` directory, and the executable inside it.
    AppBundle { dir: PathBuf, exe: PathBuf },
    /// The `.nykpak` of an app built with `--no-runtime`, which this
    /// executable (an installed Neyuki) runs.
    Payload(PathBuf),
}

/// The running app's file, or `None` under `neyuki run`.
fn app_file() -> Option<AppFile> {
    let bundle = crate::app::installed()?;
    let path = bundle.file_path()?.to_path_buf();
    if bundle.meta("runtime") == Some(crate::app::EXTERNAL_RUNTIME) {
        return Some(AppFile::Payload(path));
    }
    let exe = std::env::current_exe().ok()?;
    if crate::app::macos_payload_path(&exe).as_deref() == Some(path.as_path()) {
        let dir = exe.parent()?.parent()?.parent()?.to_path_buf();
        return Some(AppFile::AppBundle { dir, exe });
    }
    Some(AppFile::Executable(path))
}

/// The target the running app's updates are published for.
fn app_target(file: Option<&AppFile>) -> String {
    match file {
        Some(AppFile::Payload(_)) => updater::PORTABLE_TARGET.to_string(),
        _ => updater::current_target(),
    }
}

/// `__update_config()`: what the app was built with (see `update.config`).
fn builtin_config(_vm: &mut VM, _args: &[Value]) -> Result<Vec<Value>, String> {
    let file = app_file();
    let mut table = VmTable::new();
    if let Some(bundle) = crate::app::installed() {
        for (field, key) in [
            ("url", "update.url"),
            ("pubkey", "update.pubkey"),
            ("app", "identifier"),
            ("version", "version"),
        ] {
            if let Some(value) = bundle.meta(key) {
                table.set_str(field, Value::string(value.to_string()));
            }
        }
    }
    table.set_str("target", Value::string(app_target(file.as_ref())));
    table.set_str("built", Value::bool(file.is_some()));
    Ok(vec![frozen(table)])
}

/// A timeout in seconds at `index`, or the default.
fn timeout_arg(args: &[Value], index: usize) -> Result<Duration, String> {
    match args.get(index) {
        None => Ok(updater::DEFAULT_TIMEOUT),
        Some(v) if v.is_nil() => Ok(updater::DEFAULT_TIMEOUT),
        Some(_) => {
            updater::timeout_from_secs(crate::vm::libs::args::number_arg(args, index, "timeout")?)
        }
    }
}

fn opt_str_arg<'a>(args: &'a [Value], index: usize, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(index) {
        None => Ok(None),
        Some(v) if v.is_nil() => Ok(None),
        Some(_) => str_arg(args, index, name).map(Some),
    }
}

/// The release fields `lib/update.nyk` passes first: app, version, target,
/// url, size, sha256, signature and notes.
fn release_args(args: &[Value]) -> Result<Release, String> {
    let size = int_arg(args, 4, "release.size")?;
    Ok(Release {
        app: str_arg(args, 0, "release.app")?.to_string(),
        version: str_arg(args, 1, "release.version")?.to_string(),
        target: str_arg(args, 2, "release.target")?.to_string(),
        url: str_arg(args, 3, "release.url")?.to_string(),
        size: u64::try_from(size).map_err(|_| "release.size must not be negative".to_string())?,
        sha256: str_arg(args, 5, "release.sha256")?.to_ascii_lowercase(),
        signature: str_arg(args, 6, "release.signature")?.to_string(),
        notes: opt_str_arg(args, 7, "release.notes")?.map(str::to_string),
    })
}

fn release_value(release: Release, downgrade: bool) -> Value {
    let mut table = VmTable::new();
    table.set_str("app", Value::string(release.app));
    table.set_str("version", Value::string(release.version));
    table.set_str("target", Value::string(release.target));
    table.set_str("url", Value::string(release.url));
    table.set_str("size", Value::from_u64(release.size));
    table.set_str("sha256", Value::string(release.sha256));
    table.set_str("signature", Value::string(release.signature));
    if let Some(notes) = release.notes {
        table.set_str("notes", Value::string(notes));
    }
    table.set_str("downgrade", Value::bool(downgrade));
    Value::table(std::rc::Rc::new(std::cell::RefCell::new(table)))
}

/// The network permission, for a URL and whatever it redirects to.
fn allow(vm: &VM) -> updater::Allow {
    let permissions = vm.permissions.clone();
    Arc::new(move |url| permissions.check_net(url))
}

/// `__update_check(url, pubkey, app, version, target, allowDowngrade,
/// timeout?)`: the newer release, or nil.
fn builtin_check(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let url = str_arg(args, 0, "url")?.to_string();
    let config = updater::CheckConfig {
        key: updater::parse_public_key(str_arg(args, 1, "pubkey")?)?,
        app: str_arg(args, 2, "app")?.to_string(),
        version: Version::parse(str_arg(args, 3, "version")?)?,
        target: str_arg(args, 4, "target")?.to_string(),
        allow_downgrade: bool_arg(args, 5, "allowDowngrade")?,
        timeout: timeout_arg(args, 6)?,
        allow: allow(vm),
        url,
    };
    updater::check_url(&config.url)?;
    vm.permissions.check_net(&config.url)?;
    crate::vm::libs::background::run(
        vm,
        move || updater::check(&config),
        |_vm, found| {
            Ok(vec![match found {
                Some((release, downgrade)) => release_value(release, downgrade),
                None => Value::NIL,
            }])
        },
    )
}

/// The release arguments and the key to verify them with, after checking
/// that the release is one for this app: for its identifier and target when
/// they are built in, and newer than the version at argument 9 unless
/// argument 10 allows downgrades.
fn applicable_release(args: &[Value]) -> Result<(Release, updater::PublicKey), String> {
    let release = release_args(args)?;
    let key = updater::parse_public_key(str_arg(args, 8, "release.pubkey")?)?;
    let bundle = crate::app::installed();
    let installed = Installed {
        app: bundle
            .as_ref()
            .and_then(|b| b.meta("identifier"))
            .map(str::to_string),
        target: bundle.is_some().then(|| app_target(app_file().as_ref())),
        version: Version::parse(str_arg(args, 9, "release.current")?)?,
    };
    updater::check_applies(&release, &installed, bool_arg(args, 10, "allowDowngrade")?)?;
    Ok((release, key))
}

/// `__update_download(<release>, pubkey, current, allowDowngrade, dir?,
/// timeout?)`: starts the download and returns its id for `__update_poll`.
fn builtin_download(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let (release, key) = applicable_release(args)?;
    let dir = opt_str_arg(args, 11, "dir")?.map(PathBuf::from);
    let timeout = timeout_arg(args, 12)?;
    updater::check_url(&release.url)?;
    vm.permissions.check_net(&release.url)?;
    let written = dir.clone().unwrap_or_else(std::env::temp_dir);
    vm.permissions.check_write(&written.to_string_lossy())?;
    let id = updater::start_download(release, key, dir, timeout, allow(vm))?;
    Ok(vec![Value::from_u64(id)])
}

/// How long one `__update_poll` waits for progress before it reports
/// anyway, so the loop in `update.download` stays responsive.
const POLL_WAIT: Duration = Duration::from_millis(100);

/// `__update_poll(id, seen)`: waits for download `id` to get past `seen`
/// bytes and returns `received, total, path`, path once it is complete.
/// Raises the download's error when it failed.
fn builtin_poll(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let id = u64::try_from(int_arg(args, 0, "id")?).map_err(|_| "bad download id".to_string())?;
    // A negative count (the first call) returns at once.
    let seen = u64::try_from(int_arg(args, 1, "seen")?).unwrap_or(u64::MAX);
    crate::vm::libs::background::run(
        vm,
        move || updater::poll(id, seen, POLL_WAIT),
        move |_vm, progress| {
            // From here on the file is the script's.
            if progress.outcome.is_some() {
                updater::forget(id);
            }
            let path = match progress.outcome {
                Some(Ok(path)) => Value::string(path.to_string_lossy().into_owned()),
                Some(Err(err)) => return Err(err),
                None => Value::NIL,
            };
            Ok(vec![
                Value::from_u64(progress.received),
                Value::from_u64(progress.total),
                path,
            ])
        },
    )
}

/// `__update_cancel(id)`: ends download `id` and deletes its file, unless
/// `__update_poll` has returned its outcome.
fn builtin_cancel(_vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    if let Ok(id) = u64::try_from(int_arg(args, 0, "id")?) {
        updater::cancel(id);
    }
    Ok(Vec::new())
}

/// The most a macOS `.app` update may unpack to: the largest bundle `neyuki
/// build` makes, and room for the runtime.
pub(crate) const MAX_APP_BUNDLE: u64 = crate::app::bundle::MAX_TOTAL_SIZE + 512 * 1024 * 1024;

/// `__update_install(<release>, pubkey, current, allowDowngrade, path,
/// exe?)`: replaces `exe` (default: the running app) with the verified file.
fn builtin_install(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let (release, key) = applicable_release(args)?;
    let staged = PathBuf::from(str_arg(args, 11, "path")?);
    let target = match opt_str_arg(args, 12, "exe")? {
        Some(exe) => PathBuf::from(exe),
        None => match app_file() {
            Some(AppFile::Executable(exe)) => exe,
            Some(AppFile::AppBundle { dir, .. }) => dir,
            Some(AppFile::Payload(path)) => path,
            None => {
                return Err(
                    "there is no built app to replace under `neyuki run`; pass options.exe"
                        .to_string(),
                );
            }
        },
    };
    vm.permissions.check_read(&staged.to_string_lossy())?;
    vm.permissions.check_write(&target.to_string_lossy())?;
    crate::vm::libs::background::run(
        vm,
        move || {
            let bundles = updater::AppBundles {
                unpack: &|archive, dest| {
                    crate::pkg::tarball::unpack_up_to(archive, dest, MAX_APP_BUNDLE)
                },
                exchange: &exchange,
            };
            updater::install(&staged, &release, &key, &target, Some(&bundles))?;
            Ok(target)
        },
        |_vm, replaced| Ok(vec![Value::string(replaced.to_string_lossy().into_owned())]),
    )
}

/// Exchanges two paths in one step, so a stopped machine never leaves an
/// app without either version. Not every file system can.
fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        Ok(renameat_with(CWD, a, CWD, b, RenameFlags::EXCHANGE)?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (a, b);
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

/// `__update_restart(exe?, args...)`: starts the app again and exits.
fn builtin_restart(vm: &mut VM, args: &[Value]) -> Result<Vec<Value>, String> {
    let rest = args.get(1..).unwrap_or_default();
    let mut forwarded = Vec::with_capacity(rest.len());
    for i in 0..rest.len() {
        forwarded.push(str_arg(rest, i, "args")?.to_string());
    }
    let (exe, args) = match opt_str_arg(args, 0, "exe")? {
        Some(exe) => (PathBuf::from(exe), forwarded),
        None => match app_file() {
            Some(AppFile::Executable(exe)) | Some(AppFile::AppBundle { exe, .. }) => {
                (exe, forwarded)
            }
            Some(AppFile::Payload(payload)) => {
                let neyuki = std::env::current_exe()
                    .map_err(|err| format!("cannot find the Neyuki runtime: {}", err))?;
                // The new version gets no more than this one was given.
                let mut args = vec!["run".to_string()];
                args.extend(vm.permissions.to_flags()?);
                args.extend(vm.limits.to_flags());
                args.push("--".to_string());
                args.push(payload.to_string_lossy().into_owned());
                args.extend(forwarded);
                (neyuki, args)
            }
            None => {
                return Err(
                    "there is no built app to restart under `neyuki run`; pass options.exe"
                        .to_string(),
                );
            }
        },
    };
    let exe = vm.permissions.resolve_run_program(&exe.to_string_lossy())?;
    Err(updater::relaunch(&exe, &args))
}

/// `__update_cleanup()`: removes what an earlier update left beside the app,
/// if this script may write there.
fn builtin_cleanup(vm: &mut VM, _args: &[Value]) -> Result<Vec<Value>, String> {
    if let Some(
        AppFile::Executable(path) | AppFile::Payload(path) | AppFile::AppBundle { dir: path, .. },
    ) = app_file()
        && vm.permissions.check_write(&path.to_string_lossy()).is_ok()
    {
        updater::cleanup(&path);
    }
    Ok(Vec::new())
}
