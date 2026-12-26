# CloudMount

Mount **AllDebrid**, **Google Drive** and **GitHub** as a read-only drive in Windows Explorer, written in Rust.

- Copy files and folders out with Explorer, as you would from any drive.
- **Double-click a `.zip`, `.7z` or `.rar` and it opens as a folder.** Copy one file out of it, and only that file's bytes are downloaded, not the whole archive.
- **Stream video** directly from the drive. Seeking works, and the next few MB are fetched in the background while you watch.

```
M:\
├── AllDebrid\
│   ├── Magnets\<torrent>\...     ready magnets, with their folder structure
│   ├── Saved Links\
│   └── History\
├── Google Drive\
│   ├── My Drive\  Shared with me\  Shared drives\
├── GitHub\<owner>\<repo>\
│   ├── Code (main)\...
│   └── Releases\<tag>\<assets>
└── .raw\   (hidden) the same tree, with archives as plain files
```

## Why WinFsp rather than a custom driver

Windows has four ways to put a custom file system in Explorer:

| Option | Verdict |
|---|---|
| **Your own kernel driver** | Rejected. A driver must be signed through Microsoft's attestation process, which needs an EV certificate and a Partner Center account. A bug in it crashes the whole machine with a blue screen. Months of work just to reach parity with WinFsp. |
| **Projected File System (ProjFS)** | Rejected. It downloads a whole file on first read, so you can neither stream video nor read part of an archive. |
| **Cloud Files API** (how OneDrive works) | Rejected. It works through placeholder files inside an NTFS folder rather than a drive letter, it fills in placeholders one whole file at a time, and it doesn't fit virtual folders inside archives. |
| **WinFsp** (used by this app) | Chosen. It runs in user mode, has been around for years (rclone and SSHFS-Win use it), and delivers every read as an `(offset, length)` call, which is exactly what range requests and archive browsing need. |

WinFsp already *is* the "only what's needed" option. You implement about eight callbacks (`open`, `read`, `read_directory` and a few others), and all the Windows file-system work is handled for you. That adapter is `crates/winmount/src/winfs.rs`, about 400 lines.

**Licensing:** WinFsp is GPLv3 with a FLOSS exception, and so is `winfsp-rs`. That's fine for personal or open-source use. Selling the app closed-source would need a commercial WinFsp licence.

## Architecture

```
crates/core   (platform-independent, unit-tested on any OS)
  providers/   AllDebrid · Google Drive (OAuth PKCE) · GitHub · Local
  engine.rs    HTTP Range fetching, 2 MiB block LRU cache, read-ahead,
               de-duplicated in-flight requests, URL re-resolution on 401/403
  archive/     zip (central directory only) · 7z (header + per-block decode)
               · rar (own RAR4/RAR5 header parser, multi-volume sets)
  spool.rs     background decoder → temp file; reads wait only for the bytes they need
  vfs.rs       the tree, path lookup, listing cache, archive-as-folder presentation
crates/winmount
  winfs.rs     WinFsp adapter (Windows only): `Mounted::start` / `stop`
crates/cli     `cloudmount-cli` command line: `mount`, plus `ls` / `cp` / `cat` (any OS)
crates/tray    `CloudMount.exe` tray app: tao event loop, tray-icon menu,
               WebView2 settings page (ui/settings.html) talking JSON to Rust
```

### How "extract one file without downloading the archive" works

| Format | Listing reads | Opening a member reads |
|---|---|---|
| ZIP | End-of-central-directory record plus the central directory (usually the last block of the file) | **Stored:** a direct byte range, fully seekable. **Deflate/bzip2/zstd/LZMA:** only that member's compressed bytes, decoded as they arrive. |
| 7z | Start header plus the encoded header | Only the solid block containing the member. In a solid archive, members earlier in the same block must be decoded too; that's a limit of the 7z format. |
| RAR4/5 | Block headers, parsed natively. Volumes of a `.partN.rar` or `.rar/.r00` set are read in parallel. | **Stored (`-m0`, typical for video):** a direct, seekable range, even across volumes. **Compressed:** unrar reads the archive back through the mounted drive (`M:\.raw\...`), so only the ranges it needs are fetched. |

Archives nest, so a zip inside a rar inside Google Drive works too.

Measured by the integration tests, using a 30 MB zip served by a test HTTP server that records every byte it sends:
- listing the archive: **1.9 KB** fetched
- extracting two members, one of them from a nested zip: no further bytes
- reading 1 MiB from the middle of a stored member: 2 MiB fetched, including read-ahead

## Build (Windows)

1. Install **WinFsp** from https://winfsp.dev/rel/ (the default options are fine).
2. Install Rust (https://rustup.rs) with the MSVC toolchain. The `unrar` feature also needs "Desktop development with C++" from Visual Studio Build Tools.
3. Install **LLVM**, which provides the `libclang.dll` that the `winfsp-sys` crate needs to generate its bindings:
   ```powershell
   winget install LLVM.LLVM
   ```
   `.cargo/config.toml` already points `LIBCLANG_PATH` at `C:\Program Files\LLVM\bin`. If you installed LLVM somewhere else, set `LIBCLANG_PATH` yourself.
4. Build and install:
   ```powershell
   cargo build --release            # builds target\release\CloudMount.exe (tray) and cloudmount-cli.exe
   cargo install --path crates/cli  # optional: puts `cloudmount-cli` on your PATH
   # without compressed-RAR support (no C++ compiler needed):
   cargo build --release --no-default-features
   ```

## Installer

To build `dist\CloudMount-Setup-<version>.exe`:

```powershell
winget install JRSoftware.InnoSetup        # once
powershell -ExecutionPolicy Bypass -File installer\build-installer.ps1
```

The script builds the release binaries in `C:\Users\Public\cloudmount-build` (change it with `-BuildDir`). Compilers embed source paths in the exe, so building outside your user folder keeps your Windows username out of it; the script checks this and stops if it finds your user folder path. The folder is kept to speed up later builds and is safe to delete. It then downloads the WinFsp installer and checks its SHA-256 before bundling it (use `-NoWinFsp` for a smaller installer without it). Finally it compiles `installer\cloudmount.iss` with Inno Setup.

The installer:
- installs to `C:\Program Files\CloudMount`, with a Start menu shortcut and an optional desktop shortcut
- installs WinFsp silently if it isn't already present
- optionally starts CloudMount with Windows
- closes a running CloudMount before upgrading
- starts CloudMount at the end as the normal (non-administrator) user. This matters: a drive mounted by an elevated process is invisible to File Explorer.

The uninstaller stops CloudMount and removes the startup entry. It leaves your settings in `%APPDATA%\cloudmount` and leaves WinFsp installed, since other apps may use it.

Neither the installer nor the exe is code-signed, so Windows SmartScreen will warn "Windows protected your PC" on first run (click **More info → Run anyway**). Signing with a code-signing certificate removes the warning.

### Icon

`assets\cloudmount.ico` is generated from the same drawing code as the tray icon (`crates/tray/src/icon.rs`). The build embeds it, along with version details, into both `.exe` files using the `winresource` crate. That needs `rc.exe` from the Windows SDK, which comes with the Visual Studio C++ build tools. If you change the drawing, regenerate the file:

```powershell
$env:CLOUDMOUNT_WRITE_ICO=1; cargo test -p cloudmount-tray; Remove-Item env:CLOUDMOUNT_WRITE_ICO
```

## Use: the tray app (recommended)

Run **`target\release\CloudMount.exe`**. A cloud icon appears in the notification area (click the **^** arrow on the taskbar if it's hidden):

- **Left-click** the icon to open **Settings**.
- **Right-click** it for the menu: Open drive, Mount/Unmount, Refresh folders, Settings…, Start with Windows, Open log, and Quit.
- The icon is blue with a green dot when mounted, grey when not, and has a red dot when mounting failed. Hover over it for details.

On first run, Settings opens on its own. The Settings window has four tabs:

- **General:** mount and unmount, drive letter (only free letters are offered), drive name, mount at startup, start with Windows, network-drive mode, thumbnails, and archive mode.
- **Accounts:** add, edit and remove AllDebrid, Google Drive, GitHub and Local-folder accounts. Each has a **Test** button. Google Drive also has a **Sign in with Google** button that opens your browser.
- **Performance:** cache, block size, read-ahead, connections, folder cache and threads.
- **About:** where the settings file and log are, and whether WinFsp was found. If it's missing, there's a download link.

**Save** writes the settings and, if the drive is mounted, remounts it with the new settings straight away. Closing the Settings window leaves the drive mounted. Use **Quit** in the tray menu to unmount and exit.

The Settings window uses Microsoft Edge WebView2, which is built into Windows 10 and 11.

## Use: command line

```powershell
cloudmount-cli init                      # writes %APPDATA%\cloudmount\config.toml
notepad $env:APPDATA\cloudmount\config.toml
cloudmount-cli auth "Google Drive"       # one-time browser sign-in
cloudmount-cli mount                     # mounts at M: (Ctrl+C to unmount)
```

Credentials:
- **AllDebrid:** create an API key at https://alldebrid.com/apikeys/
- **Google Drive:** in Google Cloud Console, enable the Drive API and create an OAuth client of type *Desktop app*, then put its ID and secret in the config. The app only requests the `drive.readonly` scope.
- **GitHub:** a personal access token is optional. Without one you only see the repos listed under `repos = [...]`, and you get 60 API calls an hour.

These commands work on any OS, which is handy for testing without mounting:

```
cloudmount-cli ls "\AllDebrid\Magnets"
cloudmount-cli cp "\AllDebrid\Magnets\Show S01\S01.part1.rar\Show.S01E01.mkv" D:\Videos
cloudmount-cli cat "\Google Drive\My Drive\notes.txt"
```

### Config options worth knowing

- `archive_mode = "folder" | "file" | "both"`. **folder** (the default) shows archives as folders, so copying `x.zip` in Explorer copies its *contents*. To copy the original archive, use `M:\.raw\...`. **both** shows `x.zip` as a file and `x.zip (contents)` as a folder.
- `readahead_blocks` and `block_size_kb` control streaming. For 4K remuxes, try `readahead_blocks = 16`.
- `mark_offline = true` stops Explorer generating thumbnails, each of which costs remote reads. It's experimental, because some copy tools carry the offline attribute over to the copied file.
- `network_drive = true` makes Explorer treat the mount as a network share, which makes it more conservative about thumbnails and previews.

## Tests

```
cargo test -p cloudmount-core
```
The tests cover ZIP (stored, deflated, nested), 7z (solid), RAR4 and RAR5 (multi-volume stored sets, Unicode names, passwords reported as unsupported), read-ahead, and the `both` archive mode. The RAR fixtures come from the ISC-licensed `rarfile` project; see `tests/fixtures/LICENSE-rarfile-fixtures`.

## Known limitations / next steps

- The drive is read-only. Uploading would mean implementing `create`, `write` and `rename` for each provider.
- Encrypted archives and RAR recovery volumes aren't supported.
- Google Docs, Sheets and Slides are hidden, because they have no file bytes. Exporting them as `.docx` or `.pdf` could be added.
- The cache is in memory only. A disk cache would let re-watched videos play without re-downloading.
- AllDebrid "Links" can't be refreshed from Explorer yet. The listing cache expires after `dir_cache_secs`.
