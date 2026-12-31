# OpenWF-Launcher Guide

This is a simple guide on how to set up and use OpenWF-Launcher, including installing games, using mods, playing with friends, and fixing common issues.

## Table of Contents

- [First-Time Setup](#first-time-setup)
- [Installing a Warframe Version](#installing-a-warframe-version)
- [Playing and Managing Installs](#playing-and-managing-installs)
- [Playing with Friends (Multiplayer)](#playing-with-friends-multiplayer)
- [Mods and Scripts](#mods-and-scripts)
- [Server, Services, and Client Config](#server-services-and-client-config)
- [Player Data Backups and Storage](#player-data-backups-and-storage)
- [Updating the Launcher](#updating-the-launcher)
- [Folder Layout](#folder-layout)
- [FAQ and Troubleshooting](#faq-and-troubleshooting)

---

## First-Time Setup

1. Go to [Releases](https://github.com/andomort/OpenWF-Launcher/releases) and download **`openwf-launcher.exe`**.
   - You do **not** need `openwf-launcher-release.json`. The launcher uses that file in the background for update checks.
2. Put `openwf-launcher.exe` wherever you want and double-click it to run.
   - If Windows SmartScreen pops up ("Windows protected your PC"), click **More info** then **Run anyway**. This happens because it is a community-built executable without a paid signing certificate.
3. Choose a folder for your OpenWF games and data.
   - Pick a drive with plenty of free space (at least **100 GB free** is recommended if you plan to install a modern ~50 GB Warframe build, since files are temporarily staged during install).
4. Click **Install runtime**.
   - This downloads and sets up Node.js, MongoDB, SpaceNinjaServer, the OpenWF Bootstrapper, and the extraction tools automatically inside your chosen folder. You do not need to install Node.js or MongoDB on your PC yourself.

> **Portable mode (optional):** Most people do not need this, since normally the launcher only saves one tiny JSON file in AppData (`launcher-location.json`) to remember your chosen folder path and nothing else. If you still want everything kept strictly beside `openwf-launcher.exe` (for example, on a USB or external drive), place an empty file named `portable.txt` next to `openwf-launcher.exe` before opening it for the first time.

---

## Installing a Warframe Version

Open the **Versions** tab to browse the OpenWF version archive.

- Use the search box or filter chips at the top (**One-click ready only**, **Hide known issues**, or build type) to find the version you want.
- Click a version to inspect its details, size, and any known notes on the right panel.

### 1-Click Installs (Steam Releases & Update Patches)

1. Select a one-click ready version and click **Install**.
2. The launcher downloads the base build and any required patch files, extracts and verifies everything, and applies version-specific OpenWF fixes automatically.
3. You can **Pause** and **Resume** downloads safely if needed.
4. Once finished, the downloaded cache files are cleaned up automatically to save disk space (you can change this in **Settings > Storage & Backups** if you want to keep them).

### User Installation Builds (BitTorrent)

Some archived versions are only available as BitTorrent downloads:

1. Select the build in **Versions** and click **Open magnet link** to open it in your torrent client (such as qBittorrent).
2. Wait for the torrent to finish downloading.
3. Back in the launcher, click **Import downloaded folder** and select the completed folder.
4. The launcher copies and sets up the build inside your `Games` folder without touching or moving your original torrent files (so you can keep seeding if you want).

### Importing an Existing Warframe Folder

If you already have a Warframe folder on your PC (for example, a standalone install or an older manual OpenWF setup) and don't want to re-download it:

1. Open the **Play** tab and click **Import existing game**.
2. Pick the folder containing your Warframe install (the launcher also searches nested subfolders if `Warframe.x64.exe` is inside a folder like `Downloaded\Public`, and lets you pick which build if multiple are found).
3. The launcher auto-detects the build version and matches it to the OpenWF archive when possible so **Versions** shows it as Installed.
4. Optionally turn on **Also import an existing SpaceNinjaServer database** in the same window to bring over your previous save data at the same time.
5. Click **Import**. The launcher copies the files into `Games\<version>\`, adds the right Bootstrapper DLL, and leaves your original folder completely untouched.

### Older Builds & Prerequisites

- **Missing Visual C++ or DirectX:** When launching an older build, the launcher checks if your PC is missing required Microsoft Visual C++ (2010 to 2022) or DirectX (June 2010) packages and offers to download and install the official Microsoft installers for you.
- **14.0 to 17.7 Tools Bundle:** If you install a build from that era, the launcher will prompt you to provide or install the required Tools bundle automatically.
- **5.1.0 English Patch:** After installing 5.1.0, an optional one-click English patch button appears if you want to apply it.

---

## Playing and Managing Installs

Open the **Play** tab to see all of your installed Warframe versions.

- Click **Play** to start SpaceNinjaServer and launch Warframe.
  - On first login, enter any email and password you want. As long as **Create account on first in-game login** is enabled (it is on by default), SpaceNinjaServer creates your local account automatically.
- **Server WebUI:** While SpaceNinjaServer is running, click **Server WebUI** to open the SpaceNinjaServer admin/account page in your browser.
- **Start server only:** Starts SpaceNinjaServer on its own with its live console window open so you can host a server or use the WebUI without launching Warframe.
  - You can still click **Play** on any installed build while the standalone server is running. Your game will attach to that running server, and closing your game will leave the server running.
  - If both the game and server are running, you have **Stop game (keep server)** and **Stop game & server**.
  - If you launched a game with auto-start server turned off, **Start server only** stays available if you decide to start your local server while the game is open.
- **Manage menu (per build):**
  - **Open game folder:** Opens that version's folder in File Explorer (`Games\<version>\`).
  - **Verify files:** Checks your installed files against the saved integrity manifest.
  - **Quick repair:** Restores missing or modified Bootstrapper / OpenWF files for that build (useful if an antivirus deletes `dwmapi.dll`).
  - **Uninstall:** Removes that game build and its mod loadout without touching your SpaceNinjaServer save data.

> **Important:** Never run OpenWF while live retail Warframe (Steam / standalone) is open. The launcher automatically checks for live Warframe and blocks launching to protect your live account.

---

## Playing with Friends (Multiplayer)

You and your friends must be on the **same Warframe version** and connected over the same LAN, a virtual LAN tool (such as Radmin VPN or another multiplayer VPN), or port forwarding.

### Host Setup

1. Go to **Config > Multiplayer** and find **Host a server**.
2. Turn on **Allow network connections**.
3. Enter your LAN IP, Radmin VPN IP, public IP (if port forwarding), or other multiplayer VPN IP in **Host address (myAddress)**, then click **Save host settings**.
4. Check the **Windows Firewall (Node.js)** section right underneath:
   - If **Private** or **Public** is not allowed (or a block rule is found), click **Allow Node.js in Windows Firewall** and approve the Windows UAC prompt.
   - This is the most common reason friends time out when trying to connect, because Windows often classifies VPN adapters as Public networks.
5. Go to **Config > Services & NRS** and set **NRS presence for squads** to **e-nrs** (or **o-nrs** depending on your version range) and click **Save server settings**.
   - Optionally install and enable the **Chat** and **Hub** servers here as well.
6. Go to **Play** and either click **Start server only** (recommended if you want the server to stay up even when you close your game) or click **Play** on your build.
7. Quick self-test before your friend joins: open `http://<your host address>` in your browser (or on your phone if testing LAN) while the server is running. If the SpaceNinjaServer WebUI loads, your side is reachable.

### Friend Setup (Joining a Host)

1. Install the exact same Warframe version as the host from **Versions**.
2. Go to **Config > Multiplayer** and find **Join a friend's server**.
3. Turn **OFF** **Auto-start local SpaceNinjaServer** (this toggle is synced with **Config > Server**).
4. Pick the installed build, enter the host's IP/address in **Server address (server_host)**, and match the host's **HTTP port** and **HTTPS port** if they changed them from `80` and `443`.
5. Click **Save join settings**.
6. Go to **Play** and click **Play**. Your game will connect directly to the host's server without starting a local server on your PC.

---

## Mods and Scripts

Open the **Mods** tab to manage OpenWF metadata patches and scripts for U8+ 64-bit builds (excluding 32-bit 13.1.1).

- **Metadata patches (`.txt`) & Custom scripts (`.pluto` / `.lua`):** Click **+ Import mod** to import one or multiple files at once into your library (your originals stay untouched and nothing is auto-enabled). Toggle them per build, and enable **Auto-start** on scripts you want the Bootstrapper to run automatically on launch.
- **Built-in OpenWF sample scripts:** Toggle any of OpenWF's 20 built-in sample scripts (such as Chat Commands, etc.) per build.
- Most script toggles can be flipped while playing and reloaded through the Bootstrapper.

---

## Server, Services, and Client Config

Open the **Config** tab to adjust settings without manually editing JSON files (though every section also has a button to open the raw JSON file directly, and any manual OpenWF keys you add yourself are always preserved).

- **Server (`OpenWF-Core\ServerData\config.json`):**
  - **Skip tutorial for new accounts** and **Create account on first in-game login**.
  - **WebUI administrators:** Add your in-game account name so you get admin access in the Server WebUI.
  - **Local ports:** Default is HTTP `80` and HTTPS `443`. Click **Check ports** to see if another program is using them, or click **Switch to free ports** to automatically move to open ports.
  - **Launcher server options:** Toggle **Auto-start local SpaceNinjaServer** and **Show server console**.
- **Services & NRS:**
  - Install and enable optional **Stripped assets** (ability videos and extra assets), **Chat server**, and **Hub server**.
  - Choose your **NRS presence** mode for squads.
- **Client (Per-Build) (`Client Config.json`):**
  - Pick an installed build and configure fallback language, voiceover language, graphics driver (`DX9`/`DX10`/`DX11`/`DX12`), window mode, FOV override, skip mission start timer, pause always stops time, autologin, disable NRS connection, and **Keep Bootstrapper console open**.
- **Multiplayer:**
  - All host and join settings plus the Windows Firewall check in one place.

---

## Player Data Backups and Storage

Open **Settings > Storage & Backups**:

- **Keep downloaded game cache (off by default):** When off, the launcher deletes temporary base and patch downloads as soon as an install finishes. Turn this on only if you plan to switch between multiple update patches from the same base build and want to skip re-downloading shared files.
- **Clear base cache / Clear patch cache:** Manually delete any kept cache files whenever you want the space back.
- **Player data:** Your save database lives in `OpenWF-Core\ServerData\database`, separate from your game installs.
  - **Back up now:** Saves a named snapshot of your current player data.
  - **Restore:** Once you have at least one saved backup, click **Restore** next to it to roll back (the launcher automatically backs up your current data before restoring).
  - **Import database:** Copies an existing MongoDB `database` folder from an older SpaceNinjaServer folder into `OpenWF-Core\ServerData\database`. Your current active data is backed up automatically first, and your original folder is never modified.
  - **Start fresh player data:** Resets your active save database to a clean slate while keeping your backups intact.
  - **Downgrade protection:** If you launch an older Warframe version than the newest version your save database has used, the launcher warns you and lets you **Continue with backup**, **Continue without backup**, or **Cancel** so your save does not get broken by a downgrade.

---

## Updating the Launcher

- The launcher checks GitHub Releases for signed updates on startup (you can toggle this under **Settings > Updates**).
- Nothing is downloaded or replaced until you click **Download update** and **Install update & restart**.
- Every update is verified with an Ed25519 signature and SHA-256 checksum before applying, and automatically rolls back if the updated executable fails to start.
- You can also update manually at any time by replacing `openwf-launcher.exe` with the newest release from GitHub. Your games, saves, and settings stay intact.

---

## Folder Layout

Inside the folder you picked during setup, the launcher keeps everything organized into 4 folders:

- **`Games\`**: Your installed Warframe builds, named by version (for example `Games\15.0.0\`).
- **`Mods\`**: Your imported metadata patches, custom scripts, and per-build loadouts.
- **`OpenWF-Core\`**: Native OpenWF files (`SpaceNinjaServer\`, `ServerData\`, `Bootstrapper\`, `Services\`), kept in a clean layout that anyone from the OpenWF community will recognize.
- **`Launcher\`**: Launcher-only files (`runtime\` for bundled Node.js/MongoDB/tools, `cache\`, `logs\`, `state\`, and `preferences.json`).

---

## FAQ and Troubleshooting

**Windows SmartScreen says "Windows protected your PC". Is it safe?**
Yes. The launcher is unsigned because code-signing certificates cost money for a free community project. You can check the SHA-256 checksum and VirusTotal scan on the GitHub Release page, inspect the full source code on GitHub, or build it from source yourself.

**Do I need Warframe in my Steam library to use 1-click installs?**
No. 1-click installs download the archived files directly from OpenWF's version archive and do not use your Steam account or Steam installation.

**Antivirus deleted a file or my game suddenly stopped launching.**
Antivirus programs sometimes false-flag OpenWF's Bootstrapper (`dwmapi.dll`) or patching tools. Go to **Play > Manage > Quick repair** on that build, and add an antivirus exclusion for your OpenWF folder if it keeps happening.

**Friends get "connection timed out" or cannot join my server.**
1. Make sure **Allow network connections** is on and **Host address (myAddress)** is set to your actual LAN/VPN/public IP (not `localhost`) under **Config > Multiplayer**, and that you clicked **Save host settings**.
2. Click **Check firewall** under **Config > Multiplayer > Host a server** and make sure **Private** and **Public** are both **Allowed** with **Block rule: None**. If not, click **Allow Node.js in Windows Firewall**.
3. Make sure your friend turned **OFF** **Auto-start local SpaceNinjaServer** and is on the exact same Warframe version.
4. Make sure **NRS** is set under **Config > Services & NRS**.
5. If Hamachi is giving you trouble, try Radmin VPN instead (it tends to be much more reliable on Windows).

**Port 80 or 443 is already in use.**
Go to **Config > Server**, click **Check ports**, and click **Switch to free ports**. If you are hosting multiplayer, make sure your friends enter those same custom HTTP and HTTPS ports in **Config > Multiplayer > Join a friend's server**.

**An older Warframe version crashes on launch or shows a DLL error.**
Check if the launcher prompted for Visual C++ or DirectX prerequisites. You can also try switching **Fallback graphics driver** to **DirectX 9** or **DirectX 10** and **Fallback window mode** to **Windowed** under **Config > Client (Per-Build)**.

**The Bootstrapper console window is blank.**
That is normal. When **Keep Bootstrapper console open** is enabled, the window stays open and only prints output when a Pluto/Lua script prints to it, an error occurs, or extra Bootstrapper logging is enabled.

**How do I report a bug or get help?**
Go to **Settings > Diagnostics** and click **Save support report (.txt)**. Attach that file in a GitHub Issue or in the OpenWF Discord thread along with what you were doing when the issue happened.
