# OpenWF-Launcher

OpenWF Launcher is a portable Windows launcher for playing archived versions of Warframe through [OpenWF](https://openwf.io/).

Instead of manually setting up Node.js, MongoDB, SpaceNinjaServer, Bootstrapper DLLs, and version-specific patches, you just download one `.exe`, pick a folder, and install/play Warframe builds easily all from one place.


## Getting Started

1. Go to [Releases](https://github.com/andomort/OpenWF-Launcher/releases) and download **`openwf-launcher.exe`** (you do **not** need `openwf-launcher-release.json` — the launcher checks it automatically for updates).
2. Double-click `openwf-launcher.exe` and pick a folder for your OpenWF data and games (ideally a drive with **100 GB+ free** for modern Warframe builds).
3. Click **Install runtime** to let the launcher set up SpaceNinjaServer and its required tools inside that folder.
4. Open **Versions**, pick a Warframe version, and click **Install**. Once finished, click **Play** and log in with any email and password you want to create your local offline account.

> **Heads up on disk space:** Installing a ~50 GB modern Warframe build temporarily needs about **100 GB of free space** while files are staged and verified. Once installation finishes, the launcher automatically deletes the downloaded cache to free that space. If you plan to switch frequently between update patches from the same era, you can turn on **Keep downloaded game cache** under **Settings → Storage & Backups** to avoid downloading the shared files again. It is off by default.

## Screenshots

| Play | Versions | Mods |
| --- | --- | --- |
| [![Play: installed Warframe builds ready to launch](.github/screenshots/play.png)](.github/screenshots/play.png) | [![Versions: the 232-build Warframe catalog and version inspector](.github/screenshots/versions.png)](.github/screenshots/versions.png) | [![Mods: Metadata Patches, Custom Scripts, and Built-in OpenWF scripts](.github/screenshots/mods.png)](.github/screenshots/mods.png) |

## What It Does

- **1-click game installs:** Download and install Steam releases and update patches. Older builds that need extra fixes are handled automatically, including the `14.0–17.7` Tools bundle, plus an optional 1-click `5.1.0` English patch. Manual installation remains available.
- **Automatic version archive:** Checks the OpenWF version archive for new game versions, and should automatically support 1-click downloads and installs of them without needing a launcher update.
- **BitTorrent build imports:** For User Installation builds of the game, you can open the magnet link in your own torrent client and import the finished folder without touching your original files.
- **Automatic Windows runtime setup:** Detects if an older Warframe build needs missing Microsoft Visual C++ (2010–2022) or DirectX (June 2010) and offers to install the official Microsoft packages for you.
- **Built-in Mod Manager:** Add `.txt` metadata patches and `.pluto`/`.lua` scripts, toggle them per build, and enable Auto-start for your custom scripts or OpenWF's 20 built-in sample scripts.
- **Easy Server & Client config:** Add WebUI administrators, check/switch local ports, install optional Chat/Hub servers and stripped assets, or open `config.json` and `Client Config.json` directly — even while playing.
- **Save backups, repair & safety:** Back up or reset your local player data, restore missing files with Quick Repair, prevent accidental launches while live retail Warframe is running, and export a plain-text diagnostics report for troubleshooting.
- **Signed launcher updates:** Checks GitHub Releases for updates and only downloads/installs them when you choose.
- **No telemetry:** No data is collected or sent anywhere. Internet access is only used to check for and download game versions, OpenWF components, and launcher updates.

## Requirements

- **Windows 10 or 11 (64-bit)** with Microsoft Edge WebView2 Runtime (already installed on most Windows 10/11 PCs).
- **Internet access** for downloading builds, OpenWF runtime files, and updates.
- **Optional:** A BitTorrent client (such as qBittorrent), only needed if you want to download User Installation builds of the game.

No Node.js, Rust, MongoDB, or other developer tools are needed to use the launcher.

## Common Windows Popups & Troubleshooting

- **Windows SmartScreen ("Windows protected your PC"):** Because this is an unofficial project without a paid code-signing certificate, Windows will warn you on first run. Click **More info → Run anyway**.
- **Windows Firewall:** Windows may prompt once for `node.exe` when starting the local SpaceNinjaServer. Allow it on private networks if you want LAN access, or decline if you only play locally on this PC.
- **Windows Defender / Antivirus:** Antivirus software occasionally flags OpenWF's Bootstrapper DLL (`dwmapi.dll`) or patching tools as false positives. If a build stops launching, run **Play → Manage → Quick repair**.
- **Missing WebView2 Runtime:** If startup says WebView2 is missing, install the official Microsoft Edge WebView2 Runtime (x64) and reopen the launcher.
- **Reporting a bug:** Open **Settings → Diagnostics**, click **Save support report (.txt)**, and attach it to a GitHub Issue.

## Building from Source

Requires Windows x64, Rust (stable MSVC toolchain + Windows SDK), and Node.js 22.12+.

```powershell
# Run in development mode
cd source
npm install
npm run tauri dev

# Build release executable (output: source\src-tauri\target\release\openwf-launcher.exe)
npm run tauri build
```

To run the full test suite (from the repository root after `npm install` in `source` and `npm ci` in `source\worker`):

```powershell
cargo test --manifest-path source\crates\openwf-core\Cargo.toml
cargo test --manifest-path tests\core\Cargo.toml
cargo test --manifest-path source\src-tauri\Cargo.toml
cargo clippy --manifest-path source\crates\openwf-core\Cargo.toml --all-targets -- -D warnings
cargo clippy --manifest-path source\src-tauri\Cargo.toml --all-targets -- -D warnings
cargo fmt --manifest-path source\crates\openwf-core\Cargo.toml -- --check
cargo fmt --manifest-path source\src-tauri\Cargo.toml -- --check
cargo fmt --manifest-path tests\core\Cargo.toml -- --check
Push-Location source; npm run typecheck; npm test; npm run build; Pop-Location
Push-Location source\worker; npm test; Pop-Location
```

## License

Original OpenWF-Launcher code is licensed under the **AGPL + NO CLAUDE License (AGPLNC-1.1)** (`LicenseRef-AGPLNC-1.1`). See [LICENSE](LICENSE) for the full terms.

It applies GNU AGPLv3 along with additional terms that exclude Anthropic, PBC (and its affiliates, agents, and Claude products) from receiving rights or processing this work. Because of that party-specific exclusion, AGPLNC-1.1 is a custom source-available copyleft license rather than an OSI-approved open-source license. Third-party dependencies and downloaded OpenWF components remain under their own respective licenses.

License text source: [chuyiyue/AGPLNC](https://github.com/chuyiyue/AGPLNC) (`55c3fec4fc50f67af321871a81ca130a79d03cd1`).
