# Changelog

All notable changes to this project are recorded here.

## [Unreleased]

### Changed

- Renamed the project from `ai_avc` to `transmute`: the crate, both executables
  (`transmute.exe`, `transmute_gui.exe`), the installer script
  (`installer/transmute.iss`), the portable folder (`dist\transmute`) and the
  installer output (`transmute-<version>-setup.exe`). The installer AppId is
  unchanged, so an existing install upgrades in place. The GUI's saved settings use
  a new key, so window state and choices from `ai_avc_gui` are not carried over.
- The GUI window title and the executables' file description are now
  "Transmute - video converter".
- `scripts\package.ps1`: `-AvcDir` now defaults to
  `%USERPROFILE%\Documents\transmute-avc-source` (a folder with AVC's
  `data\profiles.xml` and `gnu\mac.exe`), so packaging works without AVC installed.

## [0.1.0]

- Initial release: `ai_avc` CLI, GUI, portable packaging and installer.
