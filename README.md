# OpenWF-Launcher

OpenWF Launcher is a portable Windows launcher for playing archived versions of Warframe through [OpenWF](https://openwf.io/).

Instead of manually setting up Node.js, MongoDB, SpaceNinjaServer, Bootstrapper DLLs, and version-specific patches, you just download one `.exe`, pick a folder, and install/play Warframe builds easily all from one place.

For a full walkthrough, multiplayer setup, and troubleshooting FAQ, see **[GUIDE.md](GUIDE.md)**.


## Getting Started

1. Go to [Releases](https://github.com/andomort/OpenWF-Launcher/releases) and download **`openwf-launcher.exe`** (you do **not** need `openwf-launcher-release.json`; the launcher checks it automatically for updates).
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
- **Import existing installs & saves:** Already have a standalone/manual Warframe install or an older SpaceNinjaServer database? Use **Play → Import existing game** (with automatic version detection and optional database import) or **Settings → Storage & Backups → Player data → Import database** to copy them into the launcher without modifying your original files.
- **Built-in Mod Manager:** Add `.txt` metadata patches and `.pluto`/`.lua` scripts (single or multi-file import), toggle them per build, and enable Auto-start for your custom scripts or OpenWF's 20 built-in sample scripts.
- **Easy Server & Client config:** Add WebUI administrators, check/switch local ports, install optional Chat/Hub servers and stripped assets, or open `config.json` and `Client Config.json` directly, even while playing.
- **Multiplayer hosting and joining:** Bind SpaceNinjaServer to your LAN or VPN, run a standalone server without launching Warframe, and point a client build at a friend's server. A Windows Firewall check and one-click Node.js rule fix are built in.
- **Save backups, repair & safety:** Back up or reset your local player data, restore missing files with Quick Repair, prevent accidental launches while live retail Warframe is running, and export a plain-text diagnostics report for troubleshooting.
- **Signed launcher updates:** Checks GitHub Releases for updates and only downloads/installs them when you choose.
- **No telemetry:** No data is collected or sent anywhere. Internet access is only used to check for and download game versions, OpenWF components, and launcher updates.

## Playing with Friends

OpenWF can host a SpaceNinjaServer on your PC for friends on the same network or a virtual LAN (VPN). The host and every friend need the same Warframe version installed.

### Host

1. Open **Config → Multiplayer**, find **Host a server**, and turn on **Allow network connections**. Enter your LAN, Radmin VPN, public IP (if port forwarding), or other multiplayer VPN address in **Host address (myAddress)** and click **Save host settings**. SpaceNinjaServer reloads the bind address live if it is already running.
2. Open **Config → Services & NRS** and choose **e-nrs** or **o-nrs** for your build's version range. Optionally enable the Chat and Hub servers if you want features that use them. Click **Save server settings**.
3. Still in **Config → Multiplayer**, use **Windows Firewall (Node.js)** under **Host a server** and click **Check firewall**. If Private or Public is not allowed, click **Allow Node.js in Windows Firewall** and approve the Windows administrator prompt.
4. Open **Play** and click **Start server only** to keep SpaceNinjaServer running without launching Warframe. The standalone server card has the **Server WebUI** button, and **Config → Multiplayer** shows the address friends should use.

You can also leave the standalone server stopped and simply click **Play** on your own build. That starts the same hosted server together with your game, and friends can join while both are running. You can also click **Play** while the standalone server is already running to attach your game to it; **Stop game (keep server)** returns to standalone server mode without stopping SpaceNinjaServer.

### Friend

1. Install the same Warframe version as the host from **Versions**.
2. Open **Config → Multiplayer**, find **Join a friend's server**, and turn off **Auto-start local SpaceNinjaServer** (this is shared with **Config → Server**).
3. Still in **Join a friend's server**, select the build and enter the host's address in **Server address (server_host)**. Enter the host's HTTP and HTTPS ports as well if they are not 80 and 443. Click **Save join settings**.
4. Open **Play** and click **Play** on that build. The launcher starts your game and connects directly to the host instead of starting a local server.

### Connection Notes

- Keep SpaceNinjaServer running on the host and stay on the same LAN or VPN. Share the host address shown in **Config → Multiplayer** (for example `26.x.x.x`).
- If friends cannot connect, confirm they use the same Warframe build and the exact host address and ports. Check that your VPN or LAN allows peer traffic, and recheck **Config → Multiplayer → Host a server → Windows Firewall (Node.js)**. Allowed Private and Public status means Windows Firewall permits inbound connections for that Node.js copy.
- Windows may also show its own firewall prompt the first time Node.js binds a network interface. Allow it on Private networks and, if your VPN is classified as Public, on Public networks too.
- If you change the HTTP or HTTPS ports in **Config → Server**, restart SpaceNinjaServer so it uses the new ports, then update the friend's HTTP and HTTPS ports to match.

## Requirements

- **Windows 10 or 11 (64-bit)** with Microsoft Edge WebView2 Runtime (already installed on most Windows 10/11 PCs).
- **Internet access** for downloading builds, OpenWF runtime files, and updates.
- **Optional:** A BitTorrent client (such as qBittorrent), only needed if you want to download User Installation builds of the game.

No Node.js, Rust, MongoDB, or other developer tools are needed to use the launcher.

## Common Windows Popups & Troubleshooting

- **Windows SmartScreen ("Windows protected your PC"):** Because this is an unofficial project without a paid code-signing certificate, Windows will warn you on first run. Click **More info → Run anyway**.
- **Windows Firewall:** Windows may prompt once for `node.exe` when starting the local SpaceNinjaServer. Allow it on private networks if you want LAN access, or use **Config → Multiplayer → Host a server → Windows Firewall (Node.js)** to check status and allow Node.js. Decline if you only play locally on this PC.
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
