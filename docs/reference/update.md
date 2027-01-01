# @neyuki/update

Signed updates for apps built with `neyuki build`: find out whether a newer release is published, download it with progress, and replace the app with it once its size, SHA-256 and Ed25519 signature check out. The publisher's side, keys and the manifest format are in [Tools and runtime](../runtime.md#updating-apps).

An app takes updates from the `[app.update]` section of its `neyuki.toml`, which `neyuki build` embeds:

```toml
[app.update]
url = "https://example.com/notes/latest.json"
pubkey = "base64 printed by `neyuki update keygen`"
```

```lua
local update = require("@neyuki/update")

task.spawn(function()
    local release = update.check()
    if release == nil then return end
    print(`version {release.version} is available: {release.notes}`)
    local path = update.download(release, {
        onProgress = function(received, total)
            print(`{received * 100 // total}%`)
        end,
    })
    update.install(release, path)
    update.restart()
end)
```

`check`, `download` and `install` wait off the interpreter thread, so inside a task only that task waits (and a `@nyk/ui` window stays responsive); elsewhere, including the body of a `try`, they block, as the [blocking calls](task.md#blocking-calls) of other modules do. Every failure is a Neyuki error that `try` catches.

An app only ever trusts the key it was built with: options cannot replace the built-in `pubkey`, `app` or `version`. Without `[app.update]`, and under `neyuki run`, `check` takes what is not built in from its options. Under `neyuki run` there is no app either, so `install` and `restart` need `options.exe`.

In the [sandbox](../runtime.md#sandbox-permissions-and-limits) of `neyuki run`, `check` and `download` need the network permission for every host they contact, redirects included, `download` needs to write to the directory it uses (the system's temporary one unless `options.dir` names another), `install` needs to read the file and write the app, and `restart` needs to run it. A `--no-runtime` app is restarted with the permissions and what is left of the limits it was started with.

## update.config(): Config

What the app was built with: `url`, `pubkey` (base64), `app` (the `[app] identifier`), `version`, `target` (the platform its updates are published for, such as `x86_64-linux`, `aarch64-macos`, `x86_64-windows` or `nykpak` for a `--no-runtime` app) and `built` (false under `neyuki run`). The table is frozen.

```lua
print(update.config().version) -- 1.3.0
```

## update.check(options: CheckOptions?): Release?

Fetches the update manifest and returns the release for this app's target, or `nil` when the app is up to date or the manifest has no build for its target. The signature is verified before anything in the manifest is believed. Raises an error when the manifest cannot be fetched or read, is for another app, or its signature does not verify.

A release is only returned when its version is newer than the app's (semver order, so `1.4.0-rc.1` comes before `1.4.0`). With `allowDowngrade = true` an older one is returned too, with `downgrade = true`.

`options` may hold:

- `url`: another manifest URL, for example a beta channel. It must use `https://` (plain `http://` only to `localhost` and `127.0.0.1`, for testing).
- `pubkey`, `app`, `version`: only when the app was built without them.
- `target`: only under `neyuki run`.
- `allowDowngrade`: also return an older release (default `false`).
- `timeout`: seconds to wait for the server (default 30).

The release is a frozen table: `app`, `version`, `current` (the running version), `target`, `url`, `size` (bytes), `sha256` (hex), `signature`, `notes` (may be nil), `pubkey` and `downgrade`.

```lua
local release = update.check({ url = "https://example.com/notes/beta.json" })
if release then print(release.version, release.size) end
```

## update.download(release: Release, options: DownloadOptions?): string

Downloads the release into a new private temporary directory (or `options.dir`) and returns the path of the file. `install` deletes that directory; a file in `options.dir` is yours to delete. The signature is checked again first, and the size and SHA-256 as the bytes arrive: a file larger than the signed size is cut off, and one that does not match is deleted and raises an error. `options.onProgress(received, total)` is called on the calling task as the download goes, first with `0` and last with `total`. `options.timeout` is how long to wait for the server to answer, and for more data when it stops arriving (default 30 seconds); the transfer as a whole may take as long as it needs. When `onProgress` raises an error or the task is cancelled, the download ends and its file is deleted.

```lua
local path = update.download(release, {
    onProgress = function(received, total) bar:set(received / total) end,
})
```

## update.install(release: Release, path: string, options: InstallOptions?): string

Replaces the app with the file `download` returned and returns the path it replaced. The file's size, SHA-256 and signature are checked once more, so only the signed bytes are installed, and an older release is refused unless `check` returned it as a downgrade. The running app keeps running from the files it started with until `restart`.

What is replaced:

- A built executable: the new one is written next to it and renamed over it, which is atomic, with the permissions of the old one. Windows cannot replace a running `.exe` but can rename it, so the old one becomes `<name>.update-old` first and is deleted the next time the app loads this module.
- A macOS `.app`: the release is a `.tar.gz` of the bundle, unpacked next to it (at most 1.5 GiB); the two are exchanged in one step where the file system can (APFS does), else the old bundle is first moved aside to `<name>.app.update-old`, and the old one is deleted.
- A `--no-runtime` app: its `.nykpak`, which runs on any platform's Neyuki.

`options.exe` names the file to replace instead (required under `neyuki run`). When it is a symbolic link, the file it points to is replaced. An error leaves the app as it was, and what an interrupted install left beside it is deleted the next time the app loads this module. The app must be installed where the user can write; one installed system-wide by an administrator cannot replace itself.

## update.restart(options: RestartOptions?): ()

Starts the app again and ends this process; it returns only by raising an error. `options.args` are its arguments (default: `os.args()`). On Unix the new version takes over this process, keeping its id and terminal; on Windows it starts as a new process and this one exits. A `--no-runtime` app restarts on the same installed Neyuki. Under `neyuki run`, `options.exe` must name what to start.

Close what another instance should not inherit first: an app that uses [`os.singleInstance`](os.md) should call `close()` on it before restarting, so the new version does not find the old one still holding it.

```lua
update.install(release, path)
instance:close()
update.restart()
```
