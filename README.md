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

## Applications & Rollout Status

| App | Runtime Tier | Status | Notes |
| :--- | :--- | :--- | :--- |
| `apps/probe` | Tier 1 (Native Rust) | **Ready for Phase 0** | Exports selected series via PRIDE and writes a de-identified `dicom-probe.json` (Classic vs Enhanced MR, EchoTime/TriggerTime/InversionTime, Philips `2005,100E` scaling per frame, `FrameOfReferenceUID`). |
| `apps/qsmxt` | Tier 1 (Native CLI) | **Engine implemented (Phase 1)** | Runs bundled `qsmxt.exe` + `dcm2niix.exe` (`dicom-convert` with strict `[Extra]` waiver & overwrite check → `validate` → `run` with pinned `pipeline-default.toml`), verifies BIDS magnitude/phase provenance & subject binding, converts primary `*_Chimap.nii` directly to Classic MR unsigned ppm DICOM + RWVM, validates staged DICOMs, and publishes atomically. |
| `apps/synthseg` | Tier 2 (Declarative `[webapp]`) | **Engine implemented (Phase 1)** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `synthseg.exe --mode fast\|default`) resampling labels onto the source T1w stack in physical LPS coordinates (nearest-neighbor), validating Classic MR label DICOMs, and publishing atomically with app-local VC++ 14.44 DLLs and full-tree `PACKAGE-MANIFEST.txt`. |
| `apps/synthsr` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `synthsr.exe --device cpu`) exporting a 1 mm isotropic synthetic T1w `IntensityImage` on its own `nifti-grid` with physical source-overlap verification and source `FrameOfReferenceUID` preservation. **Research only:** synthetic images may alter or fill lesions — keep the original scan for interpretation. |
| `apps/flames` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `flames.exe --offline --folds 1\|5`) producing a source-aligned Classic MR white-matter lesion `LabelMap` (`require_nonzero_voxels = false` with pure-ASCII series-wide `ImageComments` voxel count summary, narrowed FLAIR hints excluding T1-FLAIR, and an audited `allow_any_series=true` override recorded in DICOM `DerivationDescription` and `job-summary.json`). |
| `apps/n4` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `n4.exe`, pure WASM on static Node launcher, zero DLLs) producing a source-aligned N4ITK bias-corrected Classic MR `IntensityImage` with `PixelPaddingValue = 0`, percentile window (`WindowWidth >= 1`), and consistent Philips private scaling. |
| `apps/brainchop` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `brainchop.exe --model mindmap\|mindmap-fast\|mindsnap --offline`, MIT-licensed pure WASM on static Node launcher, zero DLLs) producing a source-aligned Classic MR brain parcellation `LabelMap` with resolved model provenance recorded in `DerivationDescription`. |
| `apps/totalsegmentator` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `totalsegmentator.exe --task total_mr --resolution fast\|full --offline`, 100% Apache-2.0 code & openly released TotalSegmentator v2/v2.5 weights, app-local VC++ 14.44 DLLs) producing a source-aligned Classic MR whole-body / abdominal MRI segmentation `LabelMap` (`fast` 3 mm default; `full` 1.5 mm opt-in for high-RAM consoles). |
| `apps/degibbs` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `degibbs.exe`, MPL-2.0 MRtrix3 `mrdegibbs` pure-WASM port on static Node launcher, zero DLLs) producing a source-aligned Gibbs-ringing-corrected Classic MR `IntensityImage`. |
| `apps/brain-extraction` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative dual-output `[webapp]` pipeline (`dcm2niix.exe` → `brain-extraction.exe --method synthstrip\|bet\|mindgrab --offline`, Apache-2.0 + MIT, app-local VC++ 14.44 DLLs) publishing both a skull-stripped Classic MR `IntensityImage` (`S01`) and a binary brain `LabelMap` (`S02`) in one PRIDE job. |
| `apps/musclemap` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative `[webapp]` pipeline (`dcm2niix.exe` → `musclemap.exe --model wholebody-v1.4\|... --offline`, MIT pipeline & Zenodo 21929873 checkpoint, app-local VC++ 14.44 DLLs) producing a source-aligned Classic MR sparse anatomical muscle `LabelMap`. |
| `apps/tumour-report` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative 3-series `[webapp]` pipeline (`dcm2niix.exe` → `tumour-report.exe --tumour-type glioblastoma\|meningioma\|metastasis --offline`, Apache-2.0 wrapper + BSD-2-Clause Raidionics v1.3 models + MIT/BSD-3-Clause atlases, app-local VC++ 14.44 DLLs) publishing a tumour core `LabelMap` (`S01`, all-zero healthy masks allowed), brain `LabelMap` (`S02`), and derived-pixels-only 512×512 burned-in 3-view QC summary (`S03`; zero source MR pixels, patient-linked DICOM header). |
| `apps/bison` | Tier 2 (Declarative `[webapp]`) | **Engine implemented** | Declarative multi-series 3-output `[webapp]` pipeline (`dcm2niix.exe` → `bison.exe --t1 ... [--flair ...] --output ... --offline`, Apache-2.0 wrapper & Greedy/ANTs WASM + BSD-style BISON models & MNI ICBM 2009c templates, app-local VC++ 14.44 DLLs) supporting 1-series T1w (8-class tissue labels) OR 2-series T1w + FLAIR (9-class tissue + WMH labels), binary brain mask (`S02`), and derived-pixels-only 512×512 burned-in 3-view QC summary (`S03`). |
| `apps/dwidenoise` | Tier 2 (Declarative `[webapp]`, 4D DWI) | **Engine implemented** | Declarative 4D diffusion MRI `[webapp]` pipeline (`dcm2niix.exe` → `dwidenoise.exe <input> <output_dir> --bval <input.bval>`, BSD-3-Clause DIPY Patch2Self WASM port on static Node launcher, zero DLLs) publishing a 4D Classic MR denoised diffusion series (`S01`) preserving per-volume `DiffusionBValue`, `DiffusionGradientOrientation`, and `TemporalPositionIdentifier` metadata. |
| `apps/qiba-msk` | Tier 2 (Pure-Rust `tract-onnx`) + Tier 1 Rust fit | **Pinned & parity-verified (Phase 2b)** | Deterministic one-to-one role assignment (`dess`, `mapss_t1rho`, optional `mapss_t2`), Classic MR & multi-frame Enhanced MR Philips FP 2-echo RSS & explicit `timing_source` decoding, pure-Rust zero-DLL multi-threaded `tract-onnx` segmenter (with consistent cross-series knee laterality validation), dynamic supersampled `for-identity` AND bounded 6-DOF NCC `rigid` DESS-to-MAPSS registration, variable-projection T1rho/T2 fitting, and cell-exact Classic MR `S01..S04` export + burned-in QC report. Pinned upstream DOSMA `goyal_sagittal` ONNX weights hosted at `neurodeskorg/qiba-msk-dosma` (`GPL-3.0-only`, verbatim `apps/qiba-msk/DOSMA.LICENSE`) and parity-verified live against upstream `gattia/DOSMA` (`Dice = 1.000000` across PC/FC/MTC/LTC on public Zenodo `10.5281/zenodo.3820248` clinical knee DESS + T1rho in `apps/qiba-msk/PARITY-FIXTURE.json`). |

> **Deferred upstream `neurodesk/webapps` packages:** `deface` (`app/model.manifest.json` lists `"license": "NOASSERTION"` for bundled MNI152 template assets), `vesselboost` (`UNLICENSED` / `NOASSERTION` upstream source and weights), `spinalcordtoolbox` (`UNLICENSED` / `NOASSERTION` upstream snapshot license), `hmc` (undeclared package license; 4D fMRI/DWI motion correction), and `sdc` (reverse-PE EPI distortion correction requiring PE-direction sidecars; `GPL-3.0-or-later`) are intentionally excluded from `apps/` until upstream licensing/metadata requirements are clarified; `brainchomp` (MIT-licensed pure-WASM rodent MRI brain extraction) targets preclinical rodent MRI rather than human clinical Philips MRI workflows.

## Build and Test

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
perl -c perl/pride-launch.pl
prove tests/perl_trampoline.t
python3 -m unittest discover -s tests -p 'test_*.py'
```

Check all app manifests and PRIDE XML synchronization (all upstream release URLs, archive SHA-256s, executable SHA-256s, and archive layouts live solely in `apps/<app>/app.toml`, consumed by `scripts/build-bundle.ps1` via `pride-runner validate-manifest --json` and checked/updated via `scripts/sync_webapps.py`):

```bash
for dir in apps/*; do
  manifest="$dir/app.toml"
  xml="$(find "$dir" -maxdepth 1 -name '*.xml' | head -n 1)"
  cargo run -p pride-runner -- validate-manifest --manifest "$manifest"
  cargo run -p pride-runner -- check-xml --manifest "$manifest" --xml "$xml"
done
python3 scripts/sync_webapps.py --check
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
