# Changelog

## [Unreleased]

## [1.6.0] - 2026-12-26

- New: clicking a start button asks which vault to open, including another folder or a new vault through Obsidian's vault manager. While Obsidian runs on your subscription, another vault opens without closing anything.
- New: vaults that are already open are named on the start page and left out of the list until their window is closed. If a start needs a restart, you can restart Obsidian that way; vaults that are billed differently are asked about first, and FreeLLM stays blocked while a customer vault is open.
- New: from two vaults on, an overview shows the Claude processes and the usage of each vault for today and this month.
- The app names your plan (Pro, Max or Team) instead of calling every subscription "Max".
- A vault with its own API key, token or provider is marked, and the subscription button asks before opening it.
- On the first start the app reads Claude's logs once more, to learn which folder each entry belongs to.

## [1.5.1] - 2026-12-24

- A newer version now also shows while the window is closed: a blue dot on the notification-area icon and the version in its tooltip.
- The app looks for a new version every four hours instead of once a day.

## [1.5.0] - 2026-12-24

- New: a "Claude Code" card with "Open terminal" and an update button that is only active when a newer version exists. The check asks `downloads.claude.ai` at start and every four hours; it can be switched off under "About".
- The Visual C++ runtime is built into the app: it now also starts on a PC without `VCRUNTIME140.dll`.
- Fixed: starting the app again while it is still loading now brings up its window, and says it is still starting if that takes longer.
- The app no longer starts with administrator rights ("Run as administrator"): it does not need them, and Obsidian, installers, folders and links it opens would have inherited them.
- `tasklist`, `taskkill` and Explorer are found through Windows itself instead of the `%SystemRoot%` variable, which another program of the user could change.
- A second start lets only the running app take the foreground, no longer any process.

## [1.4.0] - 2026-12-24

- Limit bars show the time left ("noch 2 h 14 min"); the clock time appears on hover.
- While Obsidian runs, the start buttons are a small restart row, and the window is as high as its content (until you resize it yourself).
- The small histories are labelled; hovering "Heute" lists the last seven days.
- Details: the Max details open right under their card without repeating the bars, "Heute" shows today only, and the FreeLLM line appears only when there is something in it.
- Settings are collapsible cards, with the path shortened at the bottom.
- Amounts are written the way the language does it ("0,65 $" in German).
- Starting the app a second time brings the running window forward; if the running app does not answer, it says so.
- A height you chose yourself is given up again when the window returns to its old height or is opened again from the tray.
- The balance details are laid out more clearly, with a button to enter or change the starting value.
- Fixed: after a start the FreeLLM key was shown as "store not readable".
- Fixed: with the settings open, Tab could reach and press buttons hidden behind them.

## [1.3.1] - 2026-12-24

- **Changed default:** while the app recognises Max, it now asks Anthropic for the Max limits by itself, so the limit bars appear without switching anything on. For this it reads Claude Code's login token and sends it to `api.anthropic.com/api/oauth/usage`, an interface that is not officially documented. The setting now has three choices: automatically with Max (default), always, and off.
- If you had switched the request off in 1.2 or 1.3, choose "Off" once: those versions did not record the difference between "never touched" and "switched off". Going back to an older version forgets "Off".
- The limits are refreshed every two minutes instead of every five.
- New: `app.log` in the data folder records what the app did (mode, usage request and its result, launches), without keys, tokens or paths.

## [1.3.0] - 2026-12-24

- The app now tells how a running Obsidian is billed even when it did not start it: subscription (Max), API key or FreeLLM, marked "Detected". Until now it showed "Unknown mode". It also speaks up when a start by the app says one thing and the running Claude processes show something more expensive. If the sessions differ, the most expensive case is shown.
- To do this, the app reads the environment of the Claude processes running below Obsidian, looks at Claude's settings files and asks Claude Code itself (`claude auth status`). No key or token is stored or shown; the privacy section of the README has the details and the limits. Anything unclear stays "unknown".

## [1.2.1] - 2026-12-24

- When FreeLLMAPI is not installed, the FreeLLM tile says "Install" ("Start with FreeLLM anyway" stays below it), and a FreeLLM start that finds nothing says so instead of "not running" or "no key". A server that answers at the configured address is used as before, wherever it is installed.
- "Install" loads the setup of the latest release from github.com/tashfeenahmed/freellmapi, after showing version, size and origin and only after you agree. The file is kept only if size and the SHA-256 listed by GitHub match, and it is checked again right before it starts. FreeLLMAPI is a third-party program and its setup is currently not signed. It is a one-click setup: once started it installs without further questions and may start FreeLLMAPI. The checks cannot tell you anything about what it does.

## [1.2.0] - 2026-12-23

- Price list updated (2026-12-23): Claude Opus 5.6 and Claude Sonnet 5.6 are now priced. Before, their requests counted as "not priced".
- Coming from 1.1.0 (1.1.1 was never published): on the first start, your data moves from `%LOCALAPPDATA%\CerberusUsage` into the `config` folder next to the app, and your keys are kept. Deleting the install folder now deletes your data too, so copy `config` first if you want to keep it. Details are under [1.1.1] in `CHANGELOG.md`.
- Tidied cockpit: three start tiles (Max, API key, FreeLLM), a card for the Max limits, and three cost tiles with a small daily history and a balance bar. "Last 5 hours" moved into the Max details.
- The footer says once that costs are estimates. The notice about a missing admin key or an unavailable Cost API now sits in the balance details.
- New start button "FreeLLM": starts Obsidian against a FreeLLM API running on your own PC, with its own key. Only local addresses are accepted (`127.0.0.1`, `localhost`, `[::1]`). Before starting, the app checks the address with a TCP connect that sends no data. The first FreeLLM start after the app was launched asks you to confirm a notice: free providers may store what you send.
- Claudian requests made while Obsidian ran in FreeLLM mode are shown as free, separately, and are not added to Claude's cost. Requests from a terminal at the same time count as usual.
- New vault picker above the start buttons, for all three modes, filled from Obsidian's own vault list (read only).
- Customer-data lock for FreeLLM: every vault counts as containing customer data until you untick it in the settings, and so does an unknown vault. FreeLLM does not start such a vault. The switch "FreeLLM may open vaults with customer data" (off by default) allows it, with a confirmation at every start. While the switch is off, a red banner warns when such a vault is opened later in a FreeLLM session and offers to close Obsidian; the app cannot prevent the opening itself.
- New Max limit bars for the session (5 hours) and the week, with percent and reset time. They turn amber from 70 % and are emphasised from 90 %; values older than 15 minutes are dimmed and marked with their time. The details also list weekly limits per model when the usage request reports them. The tray tooltip shows both percentages, and a banner appears when the week reaches 90 % (you can close it once per window).
- The limits have two sources, and you set up each one yourself in the settings:
  - Claude Code's status line, through the second program `cerberus-usage-statusline.exe`. "Set up status line" adds the entry only if there is none yet and backs up an existing `settings.json` first; "Remove status line" and the uninstaller remove only the app's own entry. It needs Git Bash: without it, Claude Code runs the command through PowerShell, where it does not work.
  - A usage request to Anthropic, off by default. It reads the login token from Claude's `.credentials.json` and sends it only to `api.anthropic.com/api/oauth/usage`. This endpoint is not officially documented and may stop working.
- A status line entry you added to by hand is never removed, neither by the app nor by the uninstaller; the settings drawer says so.
- The usage request keeps its waiting time across restarts, so right after a restart the next request can take a few minutes.
- Claude's `settings.json` and `.credentials.json` are looked for in `CLAUDE_CONFIG_DIR` if it is set to an absolute path, otherwise in `%USERPROFILE%\.claude`.
- New files in the data folder: `limits-statusline.json`, `limits-api.json`, `limits-api-wait.json` and `freellm-windows.json`. The installer now ships two programs. The privacy section of the README covers the new behaviour.
- Going back to 1.1.0: remove the status line in the app first, because 1.1.0 cannot remove that entry. 1.1.0 looks in the old folder, so it starts without your settings and keys; updating to 1.2.0 again brings them back.

## [1.1.1] - 2026-11-06

- The data now lives in a `config` folder next to the app (by default `%LOCALAPPDATA%\Programs\CerberusUsage\config\`) instead of `%LOCALAPPDATA%\CerberusUsage\`: `settings.json` with your keys, the scan state, `prices.json`, `crash.log` and the installer log. If the app folder cannot be written to, the app keeps using `%LOCALAPPDATA%\CerberusUsage`.
- On the first start of this version, the data moves over by itself. Each file is copied, compared with its source and only then put in place, `settings.json` last. The old files are deleted only after everything arrived. If anything goes wrong, nothing is deleted: the app keeps running from the old folder, says so in the window and tries again at the next start. If the old folder still holds files the app does not know, it stays and the window names it.
- Deleting the install folder now deletes your data too. To keep it, copy the `config` folder first. Uninstalling with "No" keeps `config`; "Yes" removes it.
- Going back to 1.1.0 by hand finds an empty old folder: 1.1.0 then starts without your settings and keys. Update to 1.1.1 again and `config` wins.
- Only the installed app moves the old data. A copy of the exe (for example from a build folder) uses its own `config` and leaves `%LOCALAPPDATA%\CerberusUsage` alone.
- If `config` holds your settings but cannot be written to, the app keeps using it and says so in the window, instead of starting from an empty old folder.
- After the move, leftovers in the old folder (installer log, cut-short save files, the downloaded installer) are cleaned up quietly at every start.
- Fixed: the cockpit said "no admin key stored" when the settings file could not be read. It now says the key cannot be read.
- Fixed: a very long key name in a broken language file no longer fills the skip reason.

## [1.1.0] - 2026-11-06

- All settings now live in one file, `settings.json`, including the API key and the admin key. Keys are stored encrypted with Windows DPAPI by default. A switch in the settings drawer stores them as plain text instead, which makes the file portable to another PC. Either way, any program running under the same Windows user can read the keys.
- On the first start of this version, existing keys are moved from the Windows Credential Manager into the settings file automatically. The old entry is deleted only after the new one was read back and matched. If a key could not be moved, the next start tries again. If only the old entry could not be removed, the key is already moved: the old entry stays unused and goes away when the data is removed on uninstall.
- Languages are files: German and English ship with the app, and a new language is one JSON file in the `lang` folder next to the app. The language is chosen in the settings drawer, applies at once and is saved in `settings.json`. On the first start the Windows display language is used if a matching file exists, otherwise English.
- Every text of the interface comes from a language file: window, tray menu and tooltip, banners, error messages.
- The installer places `de.json` and `en.json` in `lang`. Updates overwrite these two; your own language files stay. Uninstalling with "Yes" removes the `lang` folder too.
- Going back to 1.0.x by hand is not supported. 1.0.x reads its keys from the Credential Manager, where 1.1.0 no longer keeps them, so you would have to enter the keys again.

## [1.0.1] - 2026-11-06

- Test der Update-Funktion, keine Funktionsänderung.

## [1.0.0] - 2026-11-05

Erste öffentliche Version.

- Neue Oberfläche: Cockpit mit Modus-Karte, Kosten, Guthaben und Verlauf, dazu eine Schublade für Einstellungen.
- Obsidian wahlweise mit Max-Abo oder mit API-Key starten; die Anzeige macht klar, wer bezahlt.
- Lokal geschätzte Kosten aus den Claude-Protokollen (nur Metadaten) und API-Kosten laut Anthropic mit Admin-Key.
- Guthaben-Schätzung, Monatsbudget und Warnungen im Fenster und am Tray-Symbol.
- Installer mit Startmenü-Eintrag, optionaler Desktop-Verknüpfung und optionalem Autostart; Installation pro Benutzer, ohne Admin-Rechte.
- Deinstallation fragt, ob Einstellungen, Zählerstand und gespeicherte Keys ebenfalls entfernt werden sollen.
- Update-Funktion: sucht beim Start und danach täglich nach neuen Versionen (abschaltbar), installiert nur nach Klick und nur mit gültiger Ed25519-Signatur.
- MIT-Lizenz, Quellcode öffentlich auf GitHub.
