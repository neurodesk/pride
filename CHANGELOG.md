# Changelog

All notable changes to `neurodesk-pride` are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.4.5] - 2026-12-24

### Changed

- `NOTICE` records the GPL-3.0-only corresponding source for the DOSMA `goyal_sagittal` weights in `qiba-msk` bundles.
- `README.md` and the operator guide warn that `qiba-msk` segmentation is not yet validated on Philips DESS (#20).
- `README.md` install steps name the bundles that contain `dcm2niix.exe` and `pride-launch.pl`.
- `deface`, `vesselboost`, `spinalcordtoolbox`, `hmc`, `sdc` and `brainchomp`, deferred in 0.1.0, now install from the signed `neurodesk/webapps` scanner catalog.

## [0.2.0] - 2026-12-18

### Added

- **Philips R12.2.0 legacy PRIDE compatibility (`crates/pride-core`, `crates/pride-dicom`, `crates/pride-runner`, `perl/pride-launch.pl`)**
  - Automatic detection of legacy R12.2.0 ROID invocations (`<SeriesInstanceUID[:StudyUID]> [key=value ...]`, including single-argument launches and blank `" "` `<CommandArguments>` placeholders) alongside the existing modern `<job-guid> <comma-separated-SeriesInstanceUIDs>` contract.
  - Mode-scoped exporter discovery with absolute-path `PRIDE_EXPORTER` / `--exporter` override support: modern GUID mode resolves `Mipnet91x64\PrideImportExport_win_cs.exe`, while legacy ROID mode also discovers standalone `G:\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe` and `E:\Research\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe` (handling Windows drive-not-ready errors cleanly).
  - Multi-series legacy export discovery & symlink-safe `merged-export` staging, pre-validation `ProtocolName` stamping (from `SeriesDescription`, max 58 chars) on private staged copies so Philips `IMPDicom`'s `PRIDE-<ProtocolName>` renaming stays distinct per series, explicit `-t IMPDicom` re-import with `DEFAULT_IMPORT_TIMEOUT` and silent exit-0 failure / ambiguous-status detection, per-launch legacy trampoline logs (`pride-launch-legacy-<timestamp>-<pid>.log`), and empty synthetic output directory cleanup.

## [0.1.0] - 2026-12-02

### Added

- **Core Philips PRIDE framework (`crates/pride-core`, `crates/pride-dicom`, `crates/pride-qiba`, `crates/pride-runner`, `perl/pride-launch.pl`)**
  - Universal thin Perl trampoline (`perl/pride-launch.pl`) stamped into every bundle, keeping job orchestration, preflight checks, DICOM conversion, and atomic publication inside the statically linked Rust binary (`pride-runner.exe`).
  - Declarative `apps/<app>/app.toml` manifests with CI-enforced PRIDE XML generation (`gen-xml` / `check-xml`) and format-preserving TOML 1.0 asset pinning (`pin-asset`).
  - Full-tree runtime integrity verification (`PACKAGE-MANIFEST.txt` + `BUNDLE-MANIFEST.txt`), list-form `PrideImportExport_win_cs.exe` invocation, GUID workspace isolation, active-job GC protection, and offline `replay` / `check-source` / `probe` / `commission` subcommands.
  - Unified Classic MR and multi-frame Enhanced MR (`1.2.840.10008.5.1.4.1.1.4.1`) DICOM engine supporting Philips private floating-point signal decoding (`FP = (SV * RS + RI) / (RS * SS)`), `LPS -> RAS` stack resampling, direct `nifti-grid` export, 4D diffusion MRI metadata preservation (`DiffusionBValue`, `DiffusionGradientOrientation`, `TemporalPositionIdentifier`), and derived-pixels-only 512×512 radiological QC report generation.
  - Pure-Rust multi-threaded CPU ONNX segmentation (`pride-qiba::onnx` via `tract-onnx`), `for-identity` + bounded 6-DOF NCC `rigid` DESS-to-MAPSS registration, and variable-projection mono-exponential T1ρ/T2 fitting with strict interior bounds and `R² >= 0.70` gating.

- **15 offline Windows PRIDE bundles (all pinned by SHA-256; `probe` verified via extracted Windows host `self-check`, and all 14 clinical apps verified inside clean Windows Server Core containers across `none`/`vc2019`)**

  | App ID | Upstream Release / Pin | Runtime & VC++ DLLs | Upstream Asset License |
  | :--- | :--- | :--- | :--- |
  | `probe` | Built-in (`pride-runner.exe`) | Static Rust (`+crt-static`), zero DLLs | Apache-2.0 |
  | `qsmxt` | `QSMxT/QSMxT` `v9.22.0` | Native CLI + app-local VC++ `14.44.35211.0` | **GPL-3.0-only** (`qsmxt.LICENSE`) + BSD-2-Clause (`dcm2niix`) |
  | `qiba-msk` | `neurodeskorg/qiba-msk-dosma` `@a547faeb4550` (upstream DOSMA `goyal_sagittal`, `Dice = 1.000000` on Zenodo `10.5281/zenodo.3820248`) | Pure-Rust `tract-onnx` (`+crt-static`), zero DLLs | **GPL-3.0-only** (`models/DOSMA.LICENSE`) |
  | `synthseg` | `synthseg-v0.11.20261119` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | Apache-2.0 + BSD-2-Clause |
  | `synthsr` | `synthsr-v0.6.20261119` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | Apache-2.0 + BSD-2-Clause |
  | `flames` | `white-matter-lesions-v0.5.20261119` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | Apache-2.0 / CC-BY-4.0 weights / MIT + BSD-2-Clause |
  | `totalsegmentator` | `totalsegmentator-v0.1.20261124` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | Apache-2.0 + BSD-2-Clause |
  | `brain-extraction` | `brain-extraction-v0.5.20261119` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | Apache-2.0 + MIT + BSD-2-Clause |
  | `musclemap` | `musclemap-v1.5.20261119` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | MIT + BSD-2-Clause |
  | `tumour-report` | `tumour-report-v0.1.20261124` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | Apache-2.0 + BSD-2-Clause + MIT + BSD-3-Clause |
  | `bison` | `bison-v0.2.20261119` + `dcm2niix v1.0.20261029` | ONNXRuntime + app-local VC++ `14.44.35211.0` | Apache-2.0 + BSD-style + BSD-2-Clause |
  | `n4` | `n4-v0.6.20261119` + `dcm2niix v1.0.20261029` | Pure WASM + static Node, zero DLLs | Apache-2.0 + MPL-2.0 / MIT + BSD-2-Clause |
  | `brainchop` | `brainchop-v0.1.20261124` + `dcm2niix v1.0.20261029` | Pure WASM + static Node, zero DLLs | MIT + BSD-2-Clause |
  | `degibbs` | `degibbs-v0.4.20261119` + `dcm2niix v1.0.20261029` | Pure WASM + static Node, zero DLLs | MPL-2.0 + BSD-2-Clause |
  | `dwidenoise` | `dwidenoise-v0.4.20261119` + `dcm2niix v1.0.20261029` | Pure WASM (Patch2Self 4D DWI) + static Node, zero DLLs | BSD-3-Clause + BSD-2-Clause |

  > **Licensing note:** The `neurodesk-pride` framework and `pride-runner.exe` are Apache-2.0. Each offline bundle ZIP is self-contained and ships all upstream license/notice files (`neurodesk-pride.LICENSE`, `NOTICE`, `THIRD_PARTY_NOTICES.txt`, and app-specific notices). Note that `qsmxt` (`qsmxt.LICENSE`) and `qiba-msk` (`models/DOSMA.LICENSE`) bundle `GPL-3.0-only` upstream components.

- **Packaging, Commissioning & CI Automation**
  - Rollback-safe Windows bundle scripts (`scripts/build-bundle.ps1`, `verify-bundle.ps1`, `install-bundle.ps1`, `uninstall-bundle.ps1`, `audit-site.ps1`, `export-vc-runtime.ps1`) plus upstream version sync checker (`scripts/sync_webapps.py`) and cross-file repository invariant tests (`tests/test_repo_invariants.py`).
  - Release workflow (`.github/workflows/release.yml`) with pre-baked `pride-servercore:vc2019` Docker image caching, optional dry-run `apps` filter (forwarded automatically by `.github/workflows/sync-webapps.yml` and refused on tag publishes), and full Windows Server Core container E2E across `none` and `vc2019` including `qiba-msk` Classic MR `for-identity` and multi-frame Enhanced MR `registration=rigid`.
  - Site commissioning checklist (`docs/site-commissioning-checklist.md`).

### Audited & Deferred Upstream `neurodesk/webapps` Candidates

- `deface` (`deface-v1.4.20261119`): deferred (`NOASSERTION` license on bundled MNI152 template assets).
- `vesselboost` (`vesselboost-v0.6.20261119`): deferred (`UNLICENSED` / `NOASSERTION` upstream source and weights).
- `spinalcordtoolbox` (`spinalcordtoolbox-v0.9.20261119`): deferred (`UNLICENSED` / `NOASSERTION` upstream snapshot license).
- `hmc` (`hmc-v0.4.20261119`): deferred (`package.json` has no license declaration; 4D fMRI/DWI motion correction).
- `sdc` (`sdc-v0.5.20261119`): deferred (multi-series reverse-PE EPI distortion correction requiring PE-direction sidecar metadata; `GPL-3.0-or-later`).
- `brainchomp` (`brainchomp-v0.1.20261124`): excluded (preclinical rodent MRI rather than human clinical Philips MRI).
