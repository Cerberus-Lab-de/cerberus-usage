# Cerberus Usage

A small Windows tray app. It launches Obsidian with your Claude subscription, an API key or a local FreeLLM API, and shows your limits and what Claude costs. The display makes it clear who is paying right now.

**[Download for Windows](https://github.com/Cerberus-Lab-de/cerberus-usage/releases/latest)** (run `CerberusUsage-Setup-<version>.exe`, per user, no admin rights; see [Install](#install) for the SmartScreen note)

<p>
  <img src="docs/screenshot.png" width="32%" align="top" alt="Cockpit: the detected billing route, the Claude Code card, limit bars for session and week, and estimated costs for today, this month and per vault">
  <img src="docs/screenshot-vaults.png" width="32%" align="top" alt="The dialog that asks which vault to open">
  <img src="docs/screenshot-max.png" width="32%" align="top" alt="Limit details with their source and the last five hours">
</p>

Screenshots show sample data.

**Website and full documentation (English and German):** [cerberus-lab.de/cerberus-usage](https://cerberus-lab.de/cerberus-usage)

Windows 10/11 x86-64 only, MIT licensed, no telemetry. The interface comes in English and German; another language is just one file (see [Languages](#languages)). Button and setting names below are quoted as they appear in the English interface. This is an independent project, not affiliated with Anthropic.

## What it does

- **Launches Obsidian** with your Claude subscription (without `ANTHROPIC_API_KEY`) or in API key mode. The key is passed to the Obsidian process only and is never set permanently. Both of these modes also remove `ANTHROPIC_AUTH_TOKEN` for the Obsidian process, because it would otherwise override any other login. In these two modes, if `ANTHROPIC_BASE_URL` or `CLAUDE_CODE_USE_BEDROCK/VERTEX/FOUNDRY` is set, it stays unchanged, but the window warns and names the variable (never its value).
- **Asks which vault to open** when you click a start button: the vaults Obsidian knows, or another folder through Obsidian's vault manager. A vault whose own settings name another key, token, address or provider is marked, and the subscription button asks before opening it. While Obsidian already runs on your subscription, another vault opens in one more window and nothing is closed. Vaults that are already open are named on the start page and left out of the list until you close their window.
- **Shows usage and Claude processes per vault** from two vaults on: today and this month, estimated like the cards, with everything outside the vaults in its own row. All vaults share your sign-in, so the limits stay one display.
- **Names your plan** (Pro, Max or Team) as `claude auth status` reports it, and remembers the last one.
- **Tells how a running Obsidian is billed**, also when you started it yourself: subscription, API key or FreeLLM, marked "Detected". Anything it cannot verify stays "unknown"; see [Privacy](#privacy-what-the-app-reads-and-sends).
- **FreeLLM mode** starts Obsidian against a FreeLLM API running on your own PC (local addresses only), with its own key; see [Privacy](#privacy-what-the-app-reads-and-sends).
- **Limit bars** for the 5-hour session and the week, fed by Claude Code's status line and by a request to Anthropic that by default runs while the app recognises your subscription (which also lists weekly limits per model in the details).
- **Checks whether Obsidian is running.** If the check fails (for example, `tasklist` is blocked), the app neither closes nor starts anything, and says so.
- **Locally estimated costs** from Claude's logs under `%USERPROFILE%\.claude\projects` (today, this month, last 5 hours, by project and model). Only metadata is read, never content. This is a calculation at list price, not Anthropic's invoice.
- **API costs according to Anthropic** through the cost API, if an admin key is stored.
- **Estimated balance:** the starting value from the Console, plus top-ups, minus API costs since the starting value.
- **Alerts** for the monthly budget, low balance and a pause after a limit: as a banner in the window and as a colored dot on the tray icon. A banner also appears when the weekly limit reaches 90 %.
- **Claude Code:** opens `claude` in a terminal with your normal login, in the folder `Claude-Terminal` below your user folder (created when missing; Claude Code asks once whether you trust it, and you answer that yourself) and shows whether a newer version exists; the update button is only active then and runs `claude update` in a window of its own. Only the native installation (`%USERPROFILE%\.local\bin\claude.exe`) is used.
- **Updates:** see below.

## Install

**Requirements:**

1. Windows 10/11 (x86-64).
2. [Claude Code](https://code.claude.com/docs/en/setup), Anthropic's CLI. Claude in Obsidian runs through it, and it is the connection to your Anthropic account. Use the native installation: an npm installation is not read, and the Claude Code buttons do not work with it.
3. [Obsidian](https://obsidian.md).
4. A Claude plugin in Obsidian. Tested on 26 December 2026 with a Claude subscription: [Claudian](https://github.com/YishenTu/claudian) 2.3.65 (the original) and the fork [ayontclaudian](https://github.com/Ayont/ayontclaudian) 5.144.4. Both use the same plugin id, so a vault can only have one of them. Both also answered through FreeLLMAPI in a separate test run with the environment the app sets (not through its start button). API key is not tested yet.
5. A connection: your Claude subscription (signed in to Claude Code with your Anthropic account), an API key, or a FreeLLMAPI on your PC.

Only the status line, a second source for the limits, also needs Git Bash.

1. Download the latest `CerberusUsage-Setup-<version>.exe` from the [releases page](https://github.com/Cerberus-Lab-de/cerberus-usage/releases) and run it.
2. The installer runs per user, without admin rights, and installs to `%LOCALAPPDATA%\Programs\CerberusUsage\`. It adds a Start menu entry; the desktop shortcut (on) and autostart (off) are checkboxes in the setup. The app appears under Windows → Apps. Start it normally: with "Run as administrator" it shows a note and quits, because everything it opens would inherit those rights.

**SmartScreen:** the installer is not signed with a Windows certificate (that costs money and is a separate decision). Windows therefore shows "Windows protected your PC" on first run. Click **More info → Run anyway**. If you want to check what you are running, build the app from source (see below).

**Uninstall:** Windows → Apps → Cerberus Usage. Every uninstall, also a silent one, first removes the status line entry that points to this install from Claude's `settings.json`, if there is one and it was not changed by hand (see [Privacy](#privacy-what-the-app-reads-and-sends)). The uninstaller asks whether the data (the `config` folder next to the app with `settings.json`, which also holds your stored keys, and the scan state) and the `lang` folder should be removed too (including language files you added yourself). If you answer "Yes", it also deletes the data folder of version 1.1.0 and older (`%LOCALAPPDATA%\CerberusUsage`) and the old Credential Manager entries `cerberus-usage` that version 1.0.x may have left. If you answer "No" (and on a silent uninstall), the `config` folder, the keys and your own language files stay; the shipped language files (`de.json`, `en.json`) go with the app. The developer's release signing key (see below) is never touched.

## Updates and signature

The app looks for a new version (this repo's releases) at startup and every four hours after that (after a failure every hour). If there is one, a subtle notice appears in the cockpit, and the notification-area icon gets a blue dot and names the version in its tooltip (a warning badge takes precedence over the dot). It installs only after you click "Update now", never in the background.

Every release contains a manifest file (`…exe.manifest.json`) next to the installer, with the version, file name, SHA-256 and an **Ed25519 signature**. The public key is built into the app. The private key is in the developer's Windows Credential Manager under the service name `cerberus-usage-release` (with a backup in the developer's password manager), never in the repo or on GitHub. The app installs nothing if the signature is wrong or missing, the checksum does not match, or the version is not newer than the running one. A hijacked GitHub account therefore cannot push an update. It could, however, replace the setup file for new installs (the app does not check the signature of those) and withhold updates.

The "Check for updates" switch in the settings drawer turns off automatic checks (no request goes to GitHub on its own then). The current version and "Check now" are there too.

## Privacy: what the app reads and sends

- **Reads locally:** Claude's logs under `%USERPROFILE%\.claude\projects` (or `%CLAUDE_CONFIG_DIR%\projects`), and **only metadata** such as time, model and token counts, never conversation content. Claude's `settings.json` is read when the settings drawer opens (and when you set up or remove the status line, or uninstall), to see whether there is a status line, and for the billing check below. Someone else's status line command is shown on screen there; it is not stored or sent.
- **Looks at the running Obsidian** to tell how it is billed. It needs no admin rights (without them Windows only allows this for processes of your own user) and changes nothing:
  - the environment and command line of the `claude.exe` processes below Obsidian (of Obsidian itself while none runs). Windows only offers this as reading the memory of that process, which some virus scanners may report. The variables can contain keys: the app copies only the `ANTHROPIC_*` and `CLAUDE_*` values, notes which of the login and routing variables are set, compares `ANTHROPIC_BASE_URL` with the FreeLLM address, takes `CLAUDE_CONFIG_DIR` and the working folder, and wipes its copies of the process memory. No key or token is stored, shown or logged.
  - Claude's managed and user `settings.json` and `.claude/settings.json` / `settings.local.json` of the folder each session works in (`env`, `apiKeyHelper`), every few seconds while Obsidian runs. While no Claude process runs, instead of those folders: Obsidian's vault list, the same files of the open vaults and Claudian's environment texts.
  - When the vault dialog opens: the same files of every known vault, to mark vaults that are billed differently.
  - `claude auth status`, run with the `claude.exe` found below Obsidian (else the one in `%USERPROFILE%\.local\bin`), when nothing above changes the route, and again about every five minutes. Its answer also names your account; the app reads only the sign-in fields and keeps none of it. In a test with Claude Code 2.1.356 the command made no network connection and left `.credentials.json` unchanged.
  - Limits: a Console account signed in with `/login` was not tested, so only the exact answer of a Max, Pro or Team subscription counts as a subscription; other plans, for example Enterprise, can be billed by use and stay unknown. Claude Code installed through npm runs as `node.exe` and is not read; such a session is judged by Obsidian's own environment. After you sign in differently, a session that already runs is shown with the new account.
- **Sends to Anthropic** (`api.anthropic.com`) only in two cases: the cost API query, if you have stored an **admin key**, and the limits request, which by default runs while the app recognises your subscription (next point). Without an admin key and with that request set to "Off", nothing goes to `api.anthropic.com`. The normal API key goes only to the Obsidian process you start, not into the app's own requests.
- **Claude Code versions** (`downloads.claude.ai`, setting "Check for Claude Code updates", on by default): at start and every four hours (after a failure every hour) the app reads which version is the newest on your update channel (`autoUpdatesChannel` in Claude's `settings.json`). The server sees your IP address and the app version in the user agent; nothing else is sent. Switched off, or while the app's settings file cannot be read, there is no request. Independently of the switch, the app runs `claude --version` when it starts and when the program file changes. `claude update` and the terminal run only when you click; what they send is up to Claude Code.
- **GitHub** (`api.github.com`, `github.com` and the release download servers) is contacted for the update check and the update download, and, only when you click "Install" for FreeLLMAPI, for the latest release of `tashfeenahmed/freellmapi` and its setup file. Automatic checks run only while "Check for updates" is on. "Check now" and "Update now" also go out when the switch is off, because you trigger them yourself. Every request reveals your IP address and the app version to GitHub (in the user agent `cerberus-usage/<version>`); it contains nothing else.
- **Limits from Anthropic** (setting "Ask Anthropic for the … limits", with your plan name, three choices). **Automatically when your plan is recognised** is the default: the app asks while a start with your subscription or a running Obsidian detected as using it is shown, and not while the settings file cannot be read. **Always** asks in every mode. **Off** never asks; if that choice cannot be saved, it holds until the app is closed. The token used is the one in the Claude config folder of the app's own environment, also when a running session uses another folder. It reads the login token Claude Code stored in `.credentials.json` and sends it only to `https://api.anthropic.com/api/oauth/usage`. It asks about every two minutes, less often when Anthropic throttles. As with any request, Anthropic sees your IP address, and the user agent carries the app version. The token is held in memory only for the request (copies made by the JSON parser and the HTTP library are not wiped). Only percentages, times, warning levels and model names are stored, in `limits-api.json`, and the time of the last request with the current wait, in `limits-api-wait.json`, so a restart does not ask sooner. The app never renews the token and never writes `.credentials.json`. The endpoint is not officially documented and may stop working.
- **Limits from Claude Code's status line** (a second source, without token and without network):
  - "Set up status line" adds one `statusLine` key to Claude Code's `settings.json`, only when you click it and only when there is no `statusLine` yet (the file is created if it does not exist). The rest of the file stays as it was.
  - Before changing an existing `settings.json`, the app writes a backup `settings.json.cu-<time>.bak` beside it. These backups stay next to Claude's settings and are never deleted automatically. They are full copies and can contain secrets such as API keys, so delete the ones you no longer need.
  - "Remove status line" and the uninstaller remove the entry again, and only while it is exactly what the app wrote (any data folder). An entry you added to, for example with `padding` or a pipe, is left as it is: remove `statusLine` by hand then, also after an uninstall, when the program it runs is gone. If `settings.json` cannot be edited safely (unreadable, not valid JSON, a symbolic link), it is left as it is.
  - The entry runs `cerberus-usage-statusline.exe`, installed beside the app. It takes the data Claude Code passes to the status line, writes only `limits-statusline.json` in the data folder (percentages and times), prints one short line and sends nothing.
  - It needs **Git Bash**: Claude Code runs the command through Git Bash when it is installed, otherwise through PowerShell, where the written command does not run. The request to Anthropic above works without Git Bash.
- **Claude's folder** for `settings.json` and `.credentials.json` is `%CLAUDE_CONFIG_DIR%` if that is set to an absolute path, otherwise `%USERPROFILE%\.claude`.
- **No telemetry.** No usage data is sent, and there are no accounts and no server of our own.
- **Keys** are stored in `settings.json` (see below), by default **encrypted with Windows DPAPI**. Never in logs or the interface; the input fields are masked.
  - **API key** (`sk-ant-…`): only for "Start with API key". It must be assigned to a workspace (scope Default), otherwise the API rejects requests.
  - **Admin key** (`sk-ant-admin01-…`): only for the cost API.
  - **FreeLLM key**: reaches only the Obsidian process you start, as `ANTHROPIC_AUTH_TOKEN`. The app's own requests never carry it.
- **FreeLLM mode** sends your prompts to a local address instead of Anthropic, so it has its own privacy notes:
  - Only local addresses are accepted (`127.0.0.1`, `localhost`, `[::1]`); anything else is rejected before the app connects to it.
  - Before starting, the app checks the address with a bare TCP connect that writes no data. A successful check only proves something is listening on that port; it does not prove that FreeLLMAPI specifically is answering, or that it will answer correctly once Obsidian starts.
  - Obsidian's own vault list, `obsidian.json` under `%APPDATA%\obsidian\`, is read to show the vault picker and to warn about customer-data vaults. This app never writes to that file.
  - `freellm-windows.json` in the data folder holds only the time windows FreeLLM mode ran in: no vault paths, no keys.
  - Requests are attributed to the free bucket (shown separately in the window, never added to Claude's cost) by matching the log's `entrypoint` field against those time windows.
  - Free or third-party LLM providers reached through FreeLLM mode may store whatever is sent to them; this app has no control over that once a request leaves the local address.
  - This adds one new network destination beyond Anthropic's API and GitHub: the local FreeLLM address, reached only for the TCP check described above.

### Keys: encrypted or plain text

DPAPI ties the encrypted keys to your Windows user on this PC. The file is useless if it is copied to another PC or user, and a key does not leak when you share or back up the file by accident. It is **not** protection against other programs: any program that runs under the same Windows user can read the keys, encrypted or not. That was just as true for the Windows Credential Manager, which 1.0.x used.

If you want to take your keys to another PC, or want a file you can read yourself, turn on "Store keys as plain text" in the settings drawer (section "Keys"; the app asks to confirm). The keys are then converted at once and stand readable in `settings.json`, also in backups and copies. Turning it off encrypts them again. To move to another PC:

1. On the old PC, turn on "Store keys as plain text".
2. Copy `settings.json` to the `config` folder next to the app on the new PC (see [Where is the data?](#where-is-the-data)).
3. On the new PC, turn "Store keys as plain text" off again.
4. On the old PC, turn it off again too, otherwise the keys stay readable there.

A file with encrypted keys from another PC or user cannot be decrypted. The app then marks the key as unusable and asks you to enter it again; nothing is overwritten.

**Moving from version 1.0.x:** on the first start of 1.1.0, the app moves your keys from the Windows Credential Manager (service `cerberus-usage`) into `settings.json` on its own, encrypted. The old entry is deleted only after the new one was read back and matched. If a key could not be moved, the old entry stays, a banner says so, and the next start tries again. If only the old entry could not be removed, the key is already moved: the old entry stays unused and goes away when the data is removed on uninstall. If `settings.json` itself is broken, nothing is moved. The release signing key is a different thing: it belongs to the developer, stays in the Credential Manager under `cerberus-usage-release` and has nothing to do with these settings.

### Where is the data?

In the `config` folder **next to the app**, by default `%LOCALAPPDATA%\Programs\CerberusUsage\config\`:

- `settings.json`: starting value, top-ups, monthly budget, alert threshold (amounts in nano-USD), update switch, the Claude Code check switch, the switch for the limits request, which weekly limit banner you closed, the chosen language, the folder paths, the FreeLLM address and vault choices, and the API, admin and FreeLLM keys (encrypted unless you turned on plain text)
- `scan_state.json`: read position in Claude's logs and the usage data read so far, including the full working folder of each entry (for the per-vault figures). If the file cannot be read, it is moved aside as `scan_state.json.bad` and the window says so once.
- `app.log`: what the app did (start and version, recognised mode, whether the usage request runs, its result, launches, Claude Code versions, update exit codes and opened terminals). Only the app's own words, no keys, tokens, paths or server texts; only changes are written, and above 256 KB it starts over. Nothing is sent anywhere.
- `limits-statusline.json`: limits as last reported by Claude Code's status line (percentages and times)
- `limits-api.json`: limits from the last successful request to Anthropic (percentages, times, warning levels, model names)
- `limits-api-wait.json`: time of the last request to Anthropic and the current wait, so a restart does not ask sooner
- `crash.log`: small text file with time, location and message on crashes
- `prices.json` (optional): your own price list, overrides the built-in one
- `update-install.log`: the installer's log of the last update; `updates\` holds a downloaded installer until the next start

**Deleting the install folder deletes your data.** The `config` folder is part of the app folder, so removing the folder by hand (or reinstalling into an empty folder) also removes `settings.json` and with it your keys. Copy `config` somewhere safe first if you want to keep it. The uninstaller keeps it when you answer "No" to the question about the data; "Yes" removes it. Updates leave it alone.

**Reinstalling into another folder:** the data stays in the `config` folder of the old install folder (after "No"). A new install in a different folder starts empty; copy the old `config` folder over first. Uninstalling that new install with "Yes" does not touch the old `config`.

**Plain text keys and shared folders:** the old data folder was private to your Windows account. If you install into a folder other accounts can read (another drive, a network share), keys stored as plain text there are readable by them too. Encrypted keys (the default) are tied to your Windows user and are useless to others.

**Fallback:** if the app folder cannot be written to, the app uses `%LOCALAPPDATA%\CerberusUsage\` as before, and the settings footer shows the path in use.

**Moving from 1.1.0:** on the first start of 1.1.1, the app moves the old `%LOCALAPPDATA%\CerberusUsage\` into `config` on its own: every file is copied, compared with its source and put in place, `settings.json` last, and the old files are deleted only after everything arrived. If a `settings.json` already exists in `config`, it wins and nothing is overwritten. If the move fails, nothing is deleted, the app keeps running from the old folder and the window says so; the next start tries again. If the old folder still holds files the app does not know, or a `settings.json` that differs from the new one (it may hold keys), it stays and the window names it. Only the installed app moves the data; a copy of the exe uses its own `config` folder and leaves the old one alone.

If `settings.json` is broken, the app shows a message with the path, blocks saving so that the file is not overwritten, and has no keys available until the file is repaired. The keys are not lost in that case, but deleting the file would delete them too: repair it instead.

The language files are not in this folder but in `lang` next to the app, see [Languages](#languages).

## Languages

German and English ship with the app. Further languages are plain files: the app reads every `*.json` file in the `lang` folder next to the executable (by default `%LOCALAPPDATA%\Programs\CerberusUsage\lang\`). Choose the language in the settings drawer under "Language"; "Open language folder" opens the folder. The choice applies at once and is saved in `settings.json`. On the first start, the app uses your Windows display language if there is a file for it, otherwise English.

**File format:** one flat JSON file per language, UTF-8, the file name does not matter:

```json
{
  "_meta": { "code": "fr", "name": "Français", "format": 1 },
  "button.quit": "Quitter",
  "format.date_short": "%d/%m"
}
```

- `_meta.code` is the language code (for example `fr` or `pt-BR`), `_meta.name` is shown in the choice, `_meta.format` must be `1`.
- A text may contain `{placeholders}` in curly braces; the app fills them in. Keep them as in the original.
- Keys starting with `format.` hold patterns and separators (date and time patterns, the thousands separator), not texts. Amounts stay in USD with a decimal point in every language.
- A text can have the endings `.one` and `.other` for singular and plural; without `.one`, `.other` is used.
- A missing key falls back to English, and a key missing there is shown as its name. A text that is empty (or only blanks) counts as missing; only `format.thousands` may be a blank on purpose.

**Add a language:** copy `en.json` in the `lang` folder, give the copy a new name, set a new `_meta.code` and `_meta.name`, translate the values, and reopen the settings drawer. The new language appears in the choice without a restart of the app.

**Updates overwrite `de.json` and `en.json`.** The installer replaces these two files on every update, so changes you make to them are lost. For a lasting custom version, make a copy with its own code (for example `de-custom`) and edit that one. Your own files are left alone by updates.

**Only use language files you trust.** A language file controls every text of the app, including warnings, security notes and cost hints, and the app cannot tell whether a translation is faithful. A file from someone else can, for example, swap the labels of two buttons or leave out the note that costs are estimates.

**Broken files never stop the app.** The app reads at most 100 files from the folder and says so in the settings drawer if there are more. A file that is not valid JSON, has no valid `_meta`, is not UTF-8, is larger than 1 MB or has a single text longer than 4 KB is skipped, and the settings drawer says which file and why. A language code that two files provide is loaded once, from the first file. The built-in German and English keep working without the folder.

**Fonts:** Latin, Cyrillic, Greek, Chinese, Japanese and Korean display correctly if Windows has a matching font. Right-to-left scripts such as Arabic and Hebrew and scripts that need letter shaping such as Hindi do not display correctly yet.

## Other paths

If Obsidian or Claude's log folder is somewhere else, enter the path in the drawer under "Paths": field, "Browse", "Save"; "Reset" goes back to automatic. Both fields are stored in `settings.json` (`obsidian_path`, `logs_root`).

Search order for Obsidian: the configured path (must point to an existing `.exe`), then `%LOCALAPPDATA%\Programs\Obsidian\Obsidian.exe`, `%ProgramFiles%\Obsidian\Obsidian.exe`, `%ProgramFiles(x86)%\Obsidian\Obsidian.exe`. A change applies the next time Obsidian starts.

Search order for logs: the configured folder, then `%CLAUDE_CONFIG_DIR%\projects`, then `%USERPROFILE%\.claude\projects`. A change applies after restarting the app.

## Limitation: individual accounts

The cost API exists only for organization accounts. For an individual account, Anthropic answers "not available". The "API costs according to Anthropic" card then says so openly, and the balance is shown without cost deduction: starting value plus top-ups. Without the cost API, the budget alert never fires.

## All costs are estimates

Local costs are calculated at list price. According to Anthropic, cost API values can lag by several hours. The balance is a calculation from starting value, top-ups and costs, not the Console balance.

## Window and quitting

The X button hides the window to the tray. Clicking the tray icon or starting the app a second time brings it back; if the running app does not answer, the second start says so. While Obsidian runs, the window is only as high as its content, until you resize it yourself. "Quit" in the tray menu waits until a launch in progress has finished.

## Build from source

Requirements: Windows 10/11 x86-64, Rust 1.95 or newer (stable; that is the minimum of the UI library egui 0.37, the edition is 2024) and the Visual Studio Build Tools. In PowerShell (not in Git Bash, whose `link.exe` gets in the way of linking):

```powershell
cargo test
cargo build --release
```

The app is then at `target\release\cerberus-usage.exe`. If a copy is running from there, it locks the file and the build fails: quit it first.

## Release process

For maintainers. Also required: [Inno Setup 6](https://jrsoftware.org/isinfo.php) (`winget install JRSoftware.InnoSetup`), the GitHub CLI (`gh`, logged in) and the signing key in the Credential Manager (created once with `cargo run --release --bin sign-release -- keygen --print-private-once`; back up the printed private key straight away, it cannot be read out later).

1. Bump the version in `Cargo.toml` and add a section to `CHANGELOG.md`. After any change to `Cargo.lock`, also run `python tools\third_party_licenses.py` (generates `installer\THIRD-PARTY-LICENSES.txt`, Python standard library only). Commit and push. The installer packs the `lang` folder (`de.json`, `en.json`); `tools\make_test_language.py` builds a test language `zz` from `en.json` for a visual check.
2. `.\release.ps1 -DryRun` checks tests, build and installer without signing or uploading.
3. `.\release.ps1` builds the installer into `dist\`, signs the manifest and asks "Release v… auf GitHub veröffentlichen? (j/n)". The release is created only after "j". The script never pushes commits.

CI (`.github/workflows/ci.yml`) runs tests and a release build on every push. It signs and publishes nothing.

## License

[MIT](LICENSE), Copyright (c) 2026 Cerberus Lab. The license texts of the bundled libraries (including the fonts) are in `THIRD-PARTY-LICENSES.txt`; the installer places them in the install folder together with `LICENSE`.
