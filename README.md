# neurodesk-pride

Generalized Philips PRIDE framework and offline Windows deployment bundles for [Neurodesk](https://www.neurodesk.org/) applications.

This repository unifies the patterns proven in `jakobmeineke/qsmxtpride` and `stebo85/pride_synthseg` into one shared Rust workspace (`pride-core`, `pride-dicom`, `pride-qiba`, `pride-runner`), one universal thin Perl trampoline (`perl/pride-launch.pl`), declarative per-app manifests (`apps/<app>/app.toml`), and reproducible offline Windows bundles.

> **Prerequisite & Research Use Only:** Philips PRIDE is extended functionality that requires the corresponding Philips **EFO (Extended Functionality Option)** key installed on the scanner host or PRIDE workstation. All Neurodesk PRIDE packages are intended for research workflows only.

## Why one shared framework?

Philips PRIDE runs on restricted, offline Windows scanner hosts with older Visual C++ runtimes (e.g., VS 2019 / 14.29), no Docker/WSL/Python preinstalled, and tight memory budgets. Rather than copying ~170 lines of Perl and diverging DICOM converters into a new repository per app, `neurodesk-pride` centralizes:

- **PRIDE handoff & isolation (`crates/pride-core`)**: strict dual-mode parsing for both modern GUID PRIDE (`<job-guid> <comma-separated-SeriesInstanceUIDs> [key=value ...]`) and legacy R12.2.0 ROID PRIDE (`<SeriesInstanceUID[:StudyUID]> [key=value ...]`, synthesizing an isolated `legacy-<uuid>` workspace, auto-discovering standalone `Tools\PrideImportExport\PrideImportExport_win_cs.exe` or an absolute `PRIDE_EXPORTER` override, stamping `ProtocolName` on private staged copies before validation, and explicitly re-importing via `-t IMPDicom`), `app.toml` manifest schema, PRIDE XML generation + drift checks, preflight `self-check` (with full-tree `PACKAGE-MANIFEST.txt` verification) before DICOM export, list-form `PrideImportExport_win_cs.exe` invocation, GUID work isolation + offline `replay` path isolation, and staged multi-series `S01_IM_0001.dcm` publication with pre-publish Classic MR validation (atomic hard links with kernel-enforced atomic no-replace rename fallback on non-hardlink filesystems).
- **Unified DICOM engine (`crates/pride-dicom`)**: recursive Classic & Enhanced MR frame catalog (including diffusion b-value & gradient metadata), upfront single-patient/single-study/Enhanced-MR `check_source_directory` gate, BIDS/QSMxT provenance & `dicom-convert` log diagnostics, Philips floating-point signal decoding (`FP = (SV * RS + RI) / (RS * SS)`) across both Classic MR and multi-frame Enhanced MR, per-slice source cloning from Classic MR stacks, single-stack 3D Enhanced MR, multi-contrast Enhanced MR frames, and 4D diffusion MRI stacks (`1.2.840.10008.5.1.4.1.1.4.1`, emitting 1-based `ReferencedFrameNumber (0008,1160)` in `SourceImageSequence` and preserving per-volume `DiffusionBValue` / `DiffusionGradientOrientation` / `TemporalPositionIdentifier` on 4D DWI outputs) with `LPS -> RAS` stack resampling and direct NIfTI-grid export (`LabelMap`, `IntensityImage`, `QuantitativeMap`, and `BurnedInReport`), reusable derived-pixels-only 512×512 radiological 3-view segmentation QC report rasterizer (`qc_report`, zero source MR pixels; patient-linked DICOM header), strict pre-publish Classic MR IOD + scaling/window validation, RWVM + UCUM (`10*-6`, `ms`) + Philips private scaling/window normalization, a Phase 0 scanner tag `probe`, and an offline scanner `commission` analyzer.
- **Declarative `[webapp]` engine (`crates/pride-runner`)**: drives single-series 3D, multi-series/multi-contrast 3D (via `[[inputs.roles]]` + `[webapp.optional_role_args]`), and 4D DWI (via `allow_4d_dwi = true` + `.bval` sidecar verification) `neurodesk/webapps` Windows NIfTI CLIs (`dcm2niix.exe` → scrubbed-env CLI with private `<work>/tmp`, `ORT_DISABLE_TELEMETRY=1`, and optional Windows Job Object memory ceiling → physical-overlap + valid-voxel + scaling-checked Classic MR DICOM + optional burned-in 512×512 segmentation QC report via `emit_qc_report = true` → atomic publish) purely from `apps/<app>/app.toml`, accepting both Classic MR and Enhanced MR inputs with zero per-app Rust boilerplate.
- **QIBA MSK quantitative engine (`crates/pride-qiba`)**: pure-Rust multi-threaded CPU ONNX 2D sagittal U-Net cartilage segmentation via `tract-onnx` (canonical DOSMA sagittal `("SI","AP","LR")` reorientation, `skimage`-equivalent order-3 cubic B-spline resize with non-duplicating mirror boundary, Gaussian antialiasing on downsampled axes, and full-volume clipping before 3D whitening, multi-class `>= 5` channel decoding mapping cartilage `1..=4` and suppressing non-cartilage meniscus/bone channels `>= 5` to background, and per-tissue largest 6-connected 3D component filtering matching upstream DOSMA `scipy.ndimage.label`; zero external DLLs), `for-identity` AND bounded 6-DOF NCC `rigid` DESS-to-MAPSS alignment with dynamic per-axis supersampling across both Classic MR and multi-frame Enhanced MR inputs, variable-projection 1-D bounded Brent mono-exponential T1rho/T2 fitting (strict interior bounds + `R^2 >= 0.70` gating, no silent clamping), schema-filtered compartment statistics, de-identified `qiba-msk-metrics.json`, and an original Apache-2.0 5x7 bitmap 512x512 burned-in QC summary renderer.
- **Single CLI (`crates/pride-runner`)**: `run`, `replay`, `gc`, `check-source`, `self-check`, `probe`, `commission`, `validate-manifest`, `gen-xml`, and `check-xml`.
- **Universal trampoline (`perl/pride-launch.pl`)**: identical thin Perl shim stamped into every offline bundle so PRIDE's `<CommandLine>` contract and early DLL-load diagnostics remain intact without duplicating orchestration code.

## Drop-in `neurodesk/webapps` CLI Archives (Zero App Duplication)

As of **`v0.4.5`**, all **61** declarative `neurodesk/webapps` MRI applications are **installed directly from untouched upstream `neurodesk/webapps` `windows-x64.zip` archives** (carrying their embedded `scanner.json` descriptor and `manifest.json`, verified against the Ed25519-signed [`scanner-catalog`](https://github.com/neurodesk/webapps/releases/tag/scanner-catalog) release) rather than duplicated inside `neurodesk-pride`. Combined with the built-in `qsmxt` and `qiba-msk` bundles, `neurodesk-pride` supports **63 offline MRI applications** plus the `probe` commissioning tool.

Download the `probe` and `qsmxt` bundles from the [v0.4.5 release](https://github.com/neurodesk/pride/releases/tag/v0.4.5), extract each ZIP, and install the extracted folders with `scripts\install-bundle.ps1 -Bundle <folder>`. `probe` provides `pride-runner.exe` and `pride-launch.pl`, and `qsmxt` provides `dcm2niix.exe`. Then install any verified `neurodesk/webapps` `windows-x64.zip` archive directly onto the PRIDE host. `pride-runner` checks the catalog against its built-in public key:

```powershell
$probe = "E:\Research\PRIDE\inlineNeurodeskProbe"
& "$probe\pride-runner.exe" install n4-0.8.20261219-windows-x64.zip `
  --install-root E:\Research\PRIDE `
  --xml-dir E:\Research\PRIDE\packageconfiguration `
  --catalog scanner-catalog.json `
  --catalog-sig scanner-catalog.json.sig `
  --dcm2niix E:\Research\PRIDE\inlineQSMxTPride\dcm2niix.exe `
  --trampoline "$probe\pride-launch.pl"
```

For air-gapped hospitals that prefer a single USB transfer file, pack the PRIDE adapter + chosen untouched `webapps` archives + signed catalog without rebuilding any app:

```powershell
.\scripts\pack-site-kit.ps1 -RunnerExe target\release\pride-runner.exe -Dcm2niixExe dcm2niix.exe `
  -Catalog scanner-catalog.json -CatalogSig scanner-catalog.json.sig -PubKey scanner-catalog.pub.pem `
  -Archive n4-0.8.20261219-windows-x64.zip -OutZip dist\pride-site-kit.zip
```

### Verified Drop-in MRI Applications (61 Apps)

| Domain | Drop-in `neurodesk/webapps` App IDs |
| :--- | :--- |
| **Structural & Pre-processing (10)** | `ants-denoise`, `brain-extraction`, `brain2print`, `deface`, `degibbs`, `easy-mp2rage`, `hmc`, `n4`, `niimath`, `synthsr` |
| **Segmentation & Atlases (8)** | `bison`, `brainchop`, `hippunfold`, `laynii`, `synthseg`, `topofit`, `vesselboost`, `vesselcharter` |
| **Neuro-oncology, Lesions & Stroke (8)** | `aria-report`, `aurora`, `calmar`, `gliomoda`, `lst-ai`, `openads`, `tumour-report`, `white-matter-lesions` |
| **Diffusion & Tractography (6)** | `dwi2trx`, `dwicorrect`, `dwidenoise`, `ivim-dki`, `noddi`, `sdc` |
| **Quantitative Relaxometry & Field Mapping (9)** | `b1-b0-mapping`, `cartilage-t1rho`, `cest-mri`, `dixon-fat`, `mt-mri`, `myelin-water`, `r2star-iron`, `t1-mapping`, `t2-mapping` |
| **Perfusion, Flow & Cardiac (6)** | `asl-perfusion`, `cardiac-cine`, `carotid-flow`, `dce-mri`, `dsc-mri`, `pc-flow` |
| **MSK, Spine, Body & Preclinical (6)** | `brainchomp`, `limbstack`, `musclemap`, `seedseg`, `spinalcordtoolbox`, `totalsegmentator` |
| **Registration & Quality Control (8)** | `ants`, `brainqcnet`, `browserqc`, `edgereg`, `elastix`, `fireants`, `greedy`, `syncro` |

## Applications & Rollout Status

| App | Runtime Tier | Status | Notes |
| :--- | :--- | :--- | :--- |
| `apps/probe` | Tier 1 (Native Rust) | **Ready for Phase 0** | Exports selected series via PRIDE and writes a de-identified `dicom-probe.json` (Classic vs Enhanced MR, EchoTime/TriggerTime/InversionTime, Philips `2005,100E` scaling per frame, `FrameOfReferenceUID`). |
| `apps/qsmxt` | Tier 1 (Native CLI) | **Engine implemented (Phase 1)** | Runs bundled `qsmxt.exe` + `dcm2niix.exe` (`dicom-convert` with strict `[Extra]` waiver & overwrite check → `validate` → `run` with pinned `pipeline-default.toml`), verifies BIDS magnitude/phase provenance & subject binding, converts primary `*_Chimap.nii` directly to Classic MR unsigned ppm DICOM + RWVM, validates staged DICOMs, and publishes atomically. |
| `apps/qiba-msk` | Tier 2 (Pure-Rust `tract-onnx`) + Tier 1 Rust fit | **Pinned & parity-verified (Phase 2b)** | Deterministic one-to-one role assignment (`dess`, `mapss_t1rho`, optional `mapss_t2`), Classic MR & multi-frame Enhanced MR Philips FP 2-echo RSS & explicit `timing_source` decoding, pure-Rust zero-DLL multi-threaded `tract-onnx` segmenter (with consistent cross-series knee laterality validation), dynamic supersampled `for-identity` AND bounded 6-DOF NCC `rigid` DESS-to-MAPSS registration, variable-projection T1rho/T2 fitting, and cell-exact Classic MR `S01..S04` export + burned-in QC report. |

> **`qiba-msk` is not validated on Philips DESS.** Its segmentation model was trained on Siemens and GE scans. Check every segmentation, and do not rely on compartment values from Philips scans until [#20](https://github.com/neurodesk/pride/issues/20) is complete.

## Build and Test

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
perl -c perl/pride-launch.pl
prove tests/perl_trampoline.t
python3 -m unittest discover -s tests -p 'test_*.py'
```

Check the built-in app manifests (`probe`, `qiba-msk`, `qsmxt`) and PRIDE XML synchronization:

```bash
for dir in apps/*; do
  manifest="$dir/app.toml"
  xml="$(find "$dir" -maxdepth 1 -name '*.xml' | head -n 1)"
  cargo run -p pride-runner -- validate-manifest --manifest "$manifest"
  cargo run -p pride-runner -- check-xml --manifest "$manifest" --xml "$xml"
done
```

Run the Phase 0 DICOM probe and offline scanner commissioning analyzer against any exported Philips `DICOM_<id>` directory or saved `dicom-probe.json` (strictly de-identified by default; pass `--include-free-text` only when safe):

```bash
cargo run -p pride-runner -- probe /path/to/DICOM_1234 --output dicom-probe.json
cargo run -p pride-runner -- commission dicom-probe.json --output commissioning-report.json
```

Build and verify an offline Windows bundle (Windows / PowerShell; pass `-Force` to overwrite a non-empty `-OutDir`):

```powershell
cargo build --release --locked
./scripts/build-bundle.ps1 -App probe -OutDir dist\probe -Zip dist\neurodesk-pride-probe-windows-x64.zip
./scripts/verify-bundle.ps1 -Bundle dist\probe
```

See [docs/architecture.md](docs/architecture.md) for the four-tier Neurodesk runtime strategy, QIBA MSK (DESS + MAPSS) design, and Phase 0 scanner verification checklist; [docs/site-commissioning-checklist.md](docs/site-commissioning-checklist.md) for the one-page Philips PRIDE commissioning runbook; [docs/pride-operator-guide.md](docs/pride-operator-guide.md) for Philips PRIDE console deployment, offline `replay`, and troubleshooting; and [CHANGELOG.md](CHANGELOG.md) for release notes and pinned bundle versions/licenses.
