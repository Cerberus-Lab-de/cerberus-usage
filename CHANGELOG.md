# Changelog

## [1.2.0] - unreleased

- Tidied cockpit: three start tiles (Max, API key, FreeLLM), a card for the Max limits, and three cost tiles with a small daily history and a balance bar. "Last 5 hours" moved into the Max details.
- The footer says once that costs are estimates. The notice about a missing admin key or an unavailable Cost API now sits in the balance details.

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
