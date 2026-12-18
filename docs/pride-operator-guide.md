# Philips PRIDE Installation & Operator Guide

This guide covers deploying, verifying, running, and troubleshooting **Neurodesk PRIDE** offline Windows packages on a Philips MRI scanner console or PRIDE workstation.

> **Research Use Only:** All Neurodesk PRIDE packages are intended for research workflows only. Always review derived maps, segmentations, and QC reports before downstream use.

---

## 1. Host Prerequisites & Directory Layout

Philips PRIDE scanner hosts are offline Windows systems with a fixed folder contract:

| Path on Philips Host | Purpose |
| :--- | :--- |
| `E:\Research\PRIDE` (mapped to `G:\Patch` / `G:\Pride`) | Root deployment directory for PRIDE packages and `packageconfiguration\` XML files. |
| `G:\Pride\<install_dir>\` | Per-app installation folder (`inlineNeurodeskProbe`, `inlineSynthSegPride`, `inlineSynthSRPride`, `inlineFLAMeSPride`, `inlineN4Pride`, `inlineBrainchopPride`, `inlineDegibbsPride`, `inlineDwiDenoisePride`, `inlineBrainExtractionPride`, `inlineMuscleMapPride`, `inlineTotalSegmentatorPride`, `inlineTumourReportPride`, `inlineBisonPride`, `inlineQSMxTPride`, `inlineQibaMskPride`). |
| `G:\Pride\packageconfiguration\<App>.xml` | PRIDE XML package registration file (generated from `app.toml`). |
| `C:\Program Files (x86)\PMS\Mipnet91x64\PrideImportExport_win_cs.exe` (or `G:\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe` / `E:\Research\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe` on R12.2.0; overridable via `PRIDE_EXPORTER`) | Philips PRIDE DICOM import/export utility (auto-discovered by `pride-runner.exe`). |
| `G:\Pride\PrideInternalInputseries\<guid>\` | Per-job input workspace: contains `pride-launch.log`, `DICOM_<id>\`, and `<app>-work\`. |
| `G:\Pride\PrideInternalOutputseries\<guid>\` | Per-job output directory: receives **only** completed, size-verified derived DICOM (`S01_IM_0001.dcm`, ...). |

### Host Resource Budgets

| Package | Install Folder | Minimum Free RAM | Visual C++ Runtime | Typical Runtime |
| :--- | :--- | :---: | :--- | :--- |
| **Phase 0 Probe** (`probe`) | `inlineNeurodeskProbe` | 512 MiB | None (`+crt-static`) | < 10 s |
| **QSMxT** (`qsmxt`) | `inlineQSMxTPride` | 4 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled inside `inlineQSMxTPride\` (required by upstream `qsmxt.exe`) | 1–5 min |
| **SynthSeg 2.0** (`synthseg`) | `inlineSynthSegPride` | 8 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineSynthSegPride\` and `synthseg\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\` | 1–4 min (`fast`) |
| **SynthSR** (`synthsr`) | `inlineSynthSRPride` | 12 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineSynthSRPride\` and `synthsr\` (note: `synthsr.exe` also links Windows `dxgi.dll` at load time, present on Desktop Windows scanner consoles) | 2–6 min (CPU) |
| **FLAMeS** (`flames`) | `inlineFLAMeSPride` | 8 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineFLAMeSPride\` and `flames\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\` | 1–5 min (`folds=1`) / 5–20 min (`folds=5`) |
| **N4 Bias Correction** (`n4`) | `inlineN4Pride` | 4 GiB | None (pure WASM + static Node launcher + static `dcm2niix.exe`; zero `.dll`/`.node` files) | 1–3 min |
| **Brainchop** (`brainchop`) | `inlineBrainchopPride` | 6 GiB | None (pure WASM + static Node launcher + static `dcm2niix.exe`; zero `.dll`/`.node` files) | 1–5 min |
| **TotalSegmentator MRI** (`totalsegmentator`) | `inlineTotalSegmentatorPride` | 8 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineTotalSegmentatorPride\` and `totalsegmentator\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\` | 1–4 min (`fast`) / 4–10 min (`full`) |
| **Degibbs** (`degibbs`) | `inlineDegibbsPride` | 4 GiB | None (pure WASM + static Node launcher + static `dcm2niix.exe`; zero `.dll`/`.node` files) | < 1 min |
| **DWI Denoise** (`dwidenoise`) | `inlineDwiDenoisePride` | 4 GiB | None (pure WASM Patch2Self + static Node launcher + static `dcm2niix.exe`; zero `.dll`/`.node` files) | 1–4 min |
| **Brain Extraction** (`brain-extraction`) | `inlineBrainExtractionPride` | 6 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineBrainExtractionPride\` and `brain-extraction\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\` | < 1 min (`bet` / `synthstrip`) |
| **MuscleMap** (`musclemap`) | `inlineMuscleMapPride` | 8 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineMuscleMapPride\` and `musclemap\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\` | 1–5 min (CPU) |
| **Tumour Report** (`tumour-report`) | `inlineTumourReportPride` | 6 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineTumourReportPride\` and `tumour-report\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\` | 2–6 min (CPU) |
| **BISON** (`bison`) | `inlineBisonPride` | 6 GiB | App-local pinned VC++ 14.44.35211.0 DLLs bundled in `inlineBisonPride\` and `bison\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\` | 10–20 min (CPU) |
| **QIBA MSK** (`qiba-msk`) | `inlineQibaMskPride` | 4 GiB | None (pure-Rust `tract-onnx`, `+crt-static`; zero `.dll`/`.node` files) | 1–3 min |

---

## 2. Installing an Offline Bundle

1. **Download the release bundle and checksum** on an internet-connected workstation from the repository's GitHub Releases page (e.g. `neurodesk-pride-probe-<tag>-windows-x64.zip` and its `.sha256` file).
2. **Verify the ZIP SHA-256** before transferring to the offline scanner host:
   ```powershell
   Get-FileHash .\neurodesk-pride-probe-v0.1.0-windows-x64.zip -Algorithm SHA256
   ```
   Confirm it matches the `.sha256` file verbatim.
3. **Extract and verify `BUNDLE-MANIFEST.txt`** (on the staging workstation or scanner host):
   ```powershell
   Expand-Archive -LiteralPath .\neurodesk-pride-probe-v0.1.0-windows-x64.zip -DestinationPath .\bundle -Force
   .\scripts\verify-bundle.ps1 -Bundle .\bundle
   ```
   Each bundle contains:
   ```text
   <bundle>\
     <install_dir>\
       pride-launch.pl
       pride-runner.exe
       app.toml
       PACKAGE-MANIFEST.txt
       neurodesk-pride.LICENSE
       NOTICE
       THIRD_PARTY_NOTICES.txt
       ... (pinned app binaries, configs, models, and third-party licenses)
     packageconfiguration\
       <App>.xml
     BUNDLE-MANIFEST.txt
   ```
4. **Install into the Philips PRIDE deployment directory** (`E:\Research\PRIDE`, which maps to `G:\Pride`):
   - **Recommended automated installer** (verifies `BUNDLE-MANIFEST.txt`, swaps `<install_dir>\` and `packageconfiguration\<App>.xml` atomically with backup/rollback, verifies `check-xml` sync, and runs `pride-runner.exe self-check`):
     ```powershell
     .\scripts\install-bundle.ps1 -Bundle .\bundle -PrideRoot E:\Research\PRIDE
     ```
   - **Clean rollback-safe uninstall** (refuses to remove an app while an active `<guid>\<work_dir_name>\.pride-job-active` marker exists or when `-InputRoot` cannot be verified, unless `-Force` is passed):
     ```powershell
     .\scripts\uninstall-bundle.ps1 -App probe -PrideRoot E:\Research\PRIDE
     ```
   - **Full-site health audit** (non-destructive; acquires/holds shared `.pride-lifecycle.lock`, verifies `PACKAGE-MANIFEST.txt` SHA-256 integrity across every installed app before executing `pride-runner.exe`, checks PRIDE XML sync, runs `self-check`, flags orphan Neurodesk XMLs/staging dirs while ignoring unrelated non-Neurodesk PRIDE XMLs in `foreign_xmls`, and summarizes active/reclaimable workspace counts; `-JsonOut` must be a new file outside `-PrideRoot` and `-InputRoot`):
     ```powershell
     .\scripts\audit-site.ps1 -PrideRoot E:\Research\PRIDE -JsonOut C:\temp\site-audit.json
     ```
   - **Or manually:** copy `<install_dir>\` into `E:\Research\PRIDE\<install_dir>\` (when upgrading, delete and replace the entire `<install_dir>\` folder rather than merging files) and copy `packageconfiguration\<App>.xml` into `E:\Research\PRIDE\packageconfiguration\`.
5. **Run the offline preflight self-check** on the scanner host before running any patient exam:
   ```powershell
   & G:\Pride\<install_dir>\pride-runner.exe self-check --manifest G:\Pride\<install_dir>\app.toml
   ```
   A passing self-check verifies bundle root integrity, free RAM budget, `PACKAGE-MANIFEST.txt` full-tree integrity (every deployed DLL, model, and script inside `<install_dir>\`), pinned `app.toml` asset hashes, ONNX model graph validity (for `qiba-msk`), and external runtime startup (`synthseg.exe self-check`, `qsmxt.exe --version`).
6. **Optional offline dry-run on an anonymized exam** (before registering on a live scanner console):
   ```powershell
   & G:\Pride\<install_dir>\pride-runner.exe replay `
       --manifest G:\Pride\<install_dir>\app.toml `
       --input-dir C:\path\to\anonymized_DICOM_dir `
       --output-dir C:\path\to\replay_output
   ```
7. **Register the package in Philips PRIDE** using the copied `packageconfiguration\<App>.xml` if PRIDE does not auto-discover new XML files in `packageconfiguration\`.

---

## 3. Running Packages in Philips PRIDE

Select the required input series in the PRIDE browser and launch the corresponding package:

### Phase 0: `Neurodesk PRIDE Scanner Probe` (`Probe.xml`)
- **Select:** 1 to 16 MR series (Classic or Enhanced MR).
- **Output:** Publishes **no** derived DICOM back to the database. Writes a strictly de-identified metadata report to:
  ```text
  G:\Pride\PrideInternalInputseries\<guid>\probe-work\dicom-probe.json
  ```
- **Sharing Phase 0 results safely & running the commissioning analyzer:** By default, `dicom-probe.json` remaps all `SeriesInstanceUID` and `FrameOfReferenceUID` values to `series_01` / `for_01` and omits `SeriesDescription` and `ProtocolName` free text so it contains no PHI and can be shared for protocol verification. Feed any saved `dicom-probe.json` (or a live `DICOM_<id>` directory) directly into the offline commissioning analyzer to get an automated per-app readiness matrix, `qiba-msk` timing/registration recommendations, and multi-contrast/4D DWI diagnostics:
  ```powershell
  & G:\Pride\inlineNeurodeskProbe\pride-runner.exe commission dicom-probe.json --output commissioning-report.json
  ```

### `Inline SynthSeg Pride` (`SynthSeg.xml`)
- **Select:** **Exactly 1** Classic MR or single-stack 3D Enhanced MR T1-weighted series. Multi-series and multi-stack/multi-dynamic Enhanced MR selections are rejected with an explicit error before processing.
- **Output:** `S01_IM_0001.dcm` .. — derived Classic MR series (`SynthSeg 2.0 labels`) on the source slice geometry using FreeSurfer label IDs.
- **Verification on first session:** Overlay `SynthSeg 2.0 labels` slice-by-slice against the source T1 and confirm left-hemisphere labels (e.g., `17` = left hippocampus) lie on the patient's **left** side.

### `Inline SynthSR Pride` (`SynthSR.xml`)
- **Select:** **Exactly 1** Classic MR or single-stack 3D Enhanced MR brain series (any clinical contrast / slice thickness). Multi-series and multi-stack/multi-dynamic Enhanced MR selections are rejected before processing.
- **Output:** `S01_IM_0001.dcm` .. — derived 1 mm isotropic synthetic T1w Classic MR intensity series (`SynthSR 1mm synthetic T1w`) written on the NIfTI 1 mm slice grid (`nifti-grid`) with `PixelPaddingValue = 0`, percentile display window (`WindowWidth >= 1`), and source `FrameOfReferenceUID` preserved whenever physical overlap with the source stack is confirmed (`>= 50%`).
- **Clinical / Research Warning:** SynthSR generates synthetic anatomy and **may alter or fill focal lesions**. Never use synthetic images for diagnostic interpretation; always retain and review the original acquired scan.

### `Inline FLAMeS Pride` (`FLAMeS.xml`)
- **Select:** **Exactly 1** Classic MR T2-FLAIR brain series (`SeriesDescription` or `ProtocolName` matching `flair`, `dark_fluid`, `dark-fluid`, or `darkfluid`, and excluding T1-FLAIR series such as `T1W_FLAIR`).
- **Options:**
  - `folds=1` (default, fast single-fold) or `folds=5` (full 5-fold ensemble; wall-clock timeout extended to 3600 s).
  - `allow_any_series=true` (default `false`, hidden from XML by default): if a valid T2-FLAIR acquisition uses a non-standard site protocol name that does not match the built-in hints, type `allow_any_series=true` in the PRIDE command arguments field before launching. This bypasses **both positive and negative** `SeriesDescription`/`ProtocolName` hint matching (including the T1-FLAIR exclusion), while preserving single-series, Classic MR, structural role (`min_contrasts`), geometry, and integrity gates, and permanently records the override in both DICOM `DerivationDescription (0008,2111)` (`[role check overridden: allow_any_series=true]`) and `<work_dir>\job-summary.json` (`metrics.role_override_requested` and `metrics.role_check_overridden`, recorded on both success and failure without overstating pre-role failures).
- **Output:** `S01_IM_0001.dcm` .. — derived Classic MR white-matter lesion mask (`FLAMeS WM lesion mask`) resampled onto the source FLAIR slices. Healthy brains with 0 detected lesions legitimately publish an all-zero label mask, whereas `NaN`, non-integer, or physically shifted outputs are rejected before publication. Every derived slice overwrites `ImageComments (0020,4000)` with a pure-ASCII series-wide voxel count summary (`Series-wide: 0 nonzero label voxels in derived mask (all-zero mask)` or `Series-wide: <N> nonzero label voxels in derived mask`) cross-checked against staged pixel data before publishing; note that `ImageComments` is optional DICOM metadata whose on-screen visibility varies by Philips console/PACS viewer, so always treat `job-summary.json` (`metrics.nonzero_voxels`) as the authoritative audit record.

### `Inline N4 Bias Correction Pride` (`N4.xml`)
- **Select:** **Exactly 1** Classic MR 3D volume.
- **Output:** `S01_IM_0001.dcm` .. — derived N4ITK bias-field-corrected Classic MR intensity series (`N4 bias-corrected`) resampled onto the source slice stack with `PixelPaddingValue = 0`, percentile display window (`WindowWidth >= 1`), and consistent Philips private scaling.

### `Inline Brainchop Pride` (`Brainchop.xml`)
- **Select:** **Exactly 1** Classic MR 3D T1-weighted brain series.
- **Options:** `model=mindmap` (default, 18-class tissue + subcortical parcellation), `model=mindmap-fast` (lighter 18-class model), or `model=mindsnap` (104-region parcellation).
- **Output:** `S01_IM_0001.dcm` .. — derived Classic MR brain parcellation label map (`Brainchop parcellation labels`) resampled onto the source T1w stack with the resolved model name preserved in `DerivationDescription (0008,2111)` (e.g. `Derived from Brainchop (model=mindmap); unsigned 16-bit label map`) so downstream viewers can distinguish 18-class MindMap from 104-region MindSnap outputs.

### `Inline TotalSegmentator MRI Pride` (`TotalSegmentator.xml`)
- **Select:** **Exactly 1** single-contrast Classic MR whole-body, abdominal, thoracic, or pelvic 3D series (e.g., a single T1w, T2w, or one individual mDixon contrast series — water, fat, in-phase, or out-of-phase). Do **not** pass a combined multi-image-type Philips mDixon series that contains multiple contrasts inside one SeriesInstanceUID (`dcm2niix` splits multi-contrast series into multiple NIfTI files, which `pride-runner` rejects to prevent ambiguous input selection).
- **Options:** `resolution=fast` (default, 3 mm single-model `total_mr` task — recommended on 8–16 GiB scanner consoles) or `resolution=full` (1.5 mm two-part `total_mr` model; hidden from XML by default — type `resolution=full` in PRIDE command arguments only on high-RAM consoles after benchmarking peak RSS, which can reach ~6 GiB on high-resolution volumes).
- **CPU Threading & Runtime:** ONNX Runtime runs CPU-only (`--offline`, telemetry disabled) using up to the host's default CPU thread count; expect 1–4 min in `fast` mode and 4–10+ min in `full` mode (`timeout_secs = 3600`).
- **Output:** `S01_IM_0001.dcm` .. — derived Classic MR whole-body / organ label map (`TotalSegmentator MRI labels`) resampled onto the source slice stack with resolved task and resolution preserved in `DerivationDescription (0008,2111)` (`Derived from TotalSegmentator MRI (task=total_mr, resolution=fast|full); unsigned 16-bit label map`).
- **Licensing & Citations (Research Use Only):** Both the `neurodesk/webapps` CLI wrapper and the openly released TotalSegmentator v2/v2.5 MRI weights are Apache-2.0 licensed. Cite Wasserthal et al., *Radiology: Artificial Intelligence* (2023) and D'Antonoli et al., *Radiology* (2025) when publishing results.

### `Inline Degibbs Pride` (`Degibbs.xml`)
- **Select:** **Exactly 1** Classic MR 3D series.
- **Output:** `S01_IM_0001.dcm` .. — derived Gibbs-ringing-corrected Classic MR intensity series (`Gibbs ringing corrected`, MPL-2.0 MRtrix3 `mrdegibbs` port, Kellner et al. 2016) resampled onto the source slice stack.

### `Inline Brain Extraction Pride` (`BrainExtraction.xml`)
- **Select:** **Exactly 1** Classic MR 3D brain series.
- **Options:** `method=synthstrip` (default ONNX deep skull-stripping), `method=bet` (fast pure-WASM QSM.rs BET), or `method=mindgrab` (deep WASM MindGrab).
- **Outputs (both published in one job):**
  - `S01_IM_0001.dcm` .. — `Brain Extraction - Brain` (skull-stripped Classic MR intensity series)
  - `S02_IM_0001.dcm` .. — `Brain Extraction - Mask` (unsigned 16-bit binary brain mask)

### `Inline MuscleMap Pride` (`MuscleMap.xml`)
- **Select:** **Exactly 1** single-contrast Classic MR or single-stack 3D Enhanced MR whole-body or regional musculoskeletal 3D series (avoid combined multi-image-type Philips mDixon series).
- **Options:** `model=wholebody-v1.4` (default MIT checkpoint, Zenodo 21929873), `wholebody-v1.3`, `abdomen-v0.0`, `forearm-v0.0`, `leg-v0.0`, `pelvis-v0.0`, or `thigh-v0.0`.
- **Output:** `S01_IM_0001.dcm` .. — derived Classic MR sparse anatomical muscle label map (`MuscleMap anatomical labels`, McKay et al. 2024) resampled onto the source slice stack.

### `Inline Tumour Report Pride` (`TumourReport.xml`)
- **Select:** **Exactly 1** Classic MR or single-stack 3D Enhanced MR post-contrast T1-weighted (`T1c`) brain series.
- **Options:** `tumour_type=glioblastoma` (default), `meningioma`, or `metastasis`.
- **Outputs (all 3 published in one job):**
  - `S01_IM_0001.dcm` .. — `Tumour Report - Tumour Mask` (unsigned 16-bit tumour core mask; all-zero masks on scans without detectable tumour are permitted and annotated via `ImageComments` and `job-summary.json`)
  - `S02_IM_0001.dcm` .. — `Tumour Report - Brain Mask` (unsigned 16-bit brain mask)
  - `S03_IM_0001.dcm` — `Tumour Report - QC Summary` (512×512 burned-in derived-pixels-only radiological 3-view segmentation QC report with per-label physical volumes in mL; zero source MR pixels, patient-linked DICOM header)

### `Inline BISON Pride` (`BISON.xml`)
- **Select:** **1 or 2** Classic MR or single-stack 3D Enhanced MR brain series from the same session:
  1. One ~1 mm T1-weighted brain series (required; runs 8-class tissue segmentation on its own).
  2. Optionally, one T2-FLAIR series (`flair`/`dark_fluid` in `SeriesDescription`/`ProtocolName`, excluding T1-FLAIR; enables 9-class BISON-WMH white matter hyperintensity segmentation).
- **Outputs (all 3 published in one job on the native T1w grid):**
  - `S01_IM_0001.dcm` .. — `BISON Tissue Labels` (unsigned 16-bit 8-class T1w or 9-class T1w+FLAIR WMH segmentation)
  - `S02_IM_0001.dcm` .. — `BISON Brain Mask` (unsigned 16-bit binary brain mask)
  - `S03_IM_0001.dcm` — `BISON QC Summary` (512×512 burned-in derived-pixels-only radiological 3-view segmentation QC report with per-class physical volumes in mL; zero source MR pixels, patient-linked DICOM header)

### `Inline DWI Denoise Pride` (`DWIDenoise.xml`)
- **Select:** **Exactly 1** multi-volume 4D diffusion MRI Classic MR or Enhanced MR series containing at least 2 diffusion-weighted volumes (`dcm2niix` must emit a `.bval` sidecar matching the 4D NIfTI volume count).
- **Output:** `S01_IM_0001.dcm` .. — derived 4D Classic MR diffusion series (`DWI Patch2Self Denoised`, BSD-3-Clause DIPY Patch2Self v1 OLS port, Fadnavis et al. 2020) preserving per-volume `DiffusionBValue`, `DiffusionDirectionality`, `DiffusionGradientOrientation`, and `TemporalPositionIdentifier` tags with series-wide consistent linear rescaling and display windowing.

> **Enhanced MR Support Note (`[webapp]` apps):** All 12 declarative `[webapp]` packages (`synthseg`, `synthsr`, `flames`, `n4`, `brainchop`, `totalsegmentator`, `degibbs`, `dwidenoise`, `brain-extraction`, `musclemap`, `tumour-report`, `bison`) accept both Classic MR (`1.2.840.10008.5.1.4.1.1.4`) and Enhanced MR (`1.2.840.10008.5.1.4.1.1.4.1`) inputs, emitting clean Classic MR derived outputs with `SourceImageSequence` carrying 1-based `ReferencedFrameNumber (0008,1160)`. Single-volume 3D apps reject multi-stack, multi-dynamic, and multi-echo Enhanced MR series fail-closed before processing.

### `Inline QSMxT Pride` (`QSMxT.xml`)
- **Select:** 1 to 8 Classic MR multi-echo GRE series containing **magnitude and phase** images (the provenance gate requires Classic MR magnitude + phase candidates).
- **Configuration:** Controlled by `G:\Pride\inlineQSMxTPride\pipeline-default.toml` (keep `export_dicom = false` so `pride-runner` writes and publishes the derived DICOM).
- **Output:** `S01_IM_0001.dcm` .. — derived Classic MR quantitative susceptibility map (`QSM susceptibility map`) with unsigned 16-bit pixels (`PixelPaddingValue = 0`), public `RescaleSlope`/`RescaleIntercept`, `RealWorldValueMappingSequence` with UCUM `10*-6` (ppm), and consistent Philips private scaling.

### `Inline QIBA MSK Pride` (`QIBA_MSK.xml`)
- **Select:** 2 to 3 Classic MR or multi-frame Enhanced MR series (`allow_enhanced_mr = true`) from the same study:
  1. One DESS / qDESS series (`dess` or `qdess` in `SeriesDescription`/`ProtocolName`, 1 or 2 echoes).
  2. One MAPSS T1rho series (`t1rho`/`t1_rho`, >= 3 spin-lock times; configured via `timing_source` in `app.toml`).
  3. Optionally, one MAPSS T2 series (`t2`, >= 3 echo/prep times; configured via `timing_source` in `app.toml`).
- **Options (`app.toml` / PRIDE `<CommandArguments>`):**
  - `seg_model=goyal_sagittal`
  - `registration=for-identity` (default; requires matching `FrameOfReferenceUID` between DESS and MAPSS) or `registration=rigid` (bounded 6-DOF coarse-to-fine NCC registration supporting inter-scan motion and differing `FrameOfReferenceUID`s with fail-closed minimum-NCC gating)
  - `laterality=auto` (default; validates consistency across all selected series using both `ImageLaterality (0020,0062)` and `Laterality (0020,0060)` plus unambiguous description hints, rejecting bilateral `B`, unpaired `U`, or contradictory left/right knees; override with `laterality=left` or `laterality=right` to assert an explicit side)
- **Outputs (all projected onto the MAPSS grid at fixed series indices):**
  - `S01_IM_*.dcm`: `QIBA MSK Cartilage Labels` (DOSMA 4-class knee cartilage labels via pure-Rust `tract-onnx`: `1=Patellar Cartilage`, `2=Femoral Cartilage`, `3=Medial Tibial Cartilage`, `4=Lateral Tibial Cartilage`)
  - `S02_IM_*.dcm`: `MAPSS T1rho (ms)` (fixed slope `0.01 ms/step`, UCUM `ms`, `SV=0` invalid)
  - `S03_IM_*.dcm`: `MAPSS T2 (ms)` (emitted when MAPSS T2 is selected; omitted otherwise)
  - `S04_IM_0001.dcm`: `QIBA MSK QC Report` (fixed series index `S04` even when T2 is omitted; 512×512 patient-linked Classic MR DICOM inheriting Patient/Study metadata so PRIDE files it under the exam, with a fresh non-anatomical `FrameOfReferenceUID`, `QualityControlImage = YES`, and no PHI in its burned-in text)
  - Retained JSON metrics: `<work_dir>\qiba-msk-metrics.json` (including per-label and aggregate `Whole Cartilage` summaries)
- **Building a `qiba-msk` offline Windows bundle:** Upstream DOSMA `goyal_sagittal` ONNX weights (`GPL-3.0-only`, `apps/qiba-msk/DOSMA.LICENSE`) and the verified clinical knee parity fixture (`apps/qiba-msk/PARITY-FIXTURE.json`, `Dice = 1.000000` on Zenodo `10.5281/zenodo.3820248`) are pinned in `apps/qiba-msk/app.toml` (`neurodeskorg/qiba-msk-dosma`):
  ```powershell
  # Assemble directly from the pinned Hugging Face commit, apps/qiba-msk/DOSMA.LICENSE, and PARITY-FIXTURE.json:
  ./scripts/build-bundle.ps1 -App qiba-msk -OutDir dist\qiba-msk `
      -Zip dist\neurodesk-pride-qiba-msk-windows-x64.zip -Force
  ./scripts/verify-bundle.ps1 -Bundle dist\qiba-msk -ExpectedManifest apps\qiba-msk\app.toml
  ./scripts/install-bundle.ps1 -Bundle dist\qiba-msk -PrideRoot E:\Research\PRIDE
  ```
  To re-export or substitute a site-local checkpoint instead, run `scripts/export-goyal-sagittal-onnx.py`, verify live parity via `scripts/verify-qiba-parity.py`, and pass explicit `-ModelPath`, `-ModelSha256`, `-ModelLicense`, and `-ParityFixture` flags to `scripts/build-bundle.ps1`.

---

## 4. Logs, Retained Intermediates, and Troubleshooting

Every job keeps full diagnostics under `G:\Pride\PrideInternalInputseries\<guid>\`:

| File / Folder | What to check |
| :--- | :--- |
| `pride-launch.log` (or `G:\Pride\PrideInternalInputseries\pride-launch-legacy-<timestamp>-<pid>.log` on R12.2.0) | Early Perl trampoline handoff, synthesized legacy workspace GUID, and `pride-runner.exe` exit status. |
| `<app>-work\self-check.log` | Preflight RAM, asset SHA-256, and external runtime checks (e.g., `synthseg.exe self-check`). |
| `<app>-work\pride-export.log` | Exact output of `PrideImportExport_win_cs.exe` (`-t DICOM`). |
| `<app>-work\pride-import.log` | Exact output of `PrideImportExport_win_cs.exe -t IMPDicom` (emitted on R12.2.0 legacy ROID consoles that require explicit DICOM re-import). |
| `<app>-work\dcm2niix.log` / `dicom-convert.log` | NIfTI / BIDS conversion output. |
| `<app>-work\synthseg.log` / `qsmxt-run.log` | Processing runtime, peak memory, and step logs. |
| `<app>-work\job-summary.json` | Shareable, PHI-free JSON summary (stage timings, `PACKAGE-MANIFEST.txt` SHA-256, coverage/valid-fit metrics, published UIDs, and stable failure code). |
| `<app>-work\derived-dicom\` | Permanent retained copy of every `S<nn>_IM_<nnnn>.dcm` copied to `PrideInternalOutputseries\<guid>`. |

To reclaim disk space from aged completed workspaces on `G:` without touching active jobs or `.pride-job.lock` reservations:

```powershell
& G:\Pride\inlineNeurodeskProbe\pride-runner.exe gc --older-than-days 30 --dry-run
& G:\Pride\inlineNeurodeskProbe\pride-runner.exe gc --older-than-days 30
```

### Common Errors & Resolutions

- **`ERR_DLOPEN_FAILED` / "DLL initialization routine failed" in `self-check.log` (`synthseg`)**
  - The host's system Visual C++ runtime is older than 14.40 (e.g. VS 2019 / 14.29). Ensure the bundle was built with `-VcRuntimeDir` so the 8 Visual C++ 14.40+ DLLs sit inside `inlineSynthSegPride\synthseg\app\node_modules\onnxruntime-node\bin\napi-v6\win32\x64\`, and re-run `verify-bundle.ps1`.
- **`free memory ... MiB is below required minimum 8192 MiB` in `self-check.log` (`synthseg`)**
  - SynthSeg performs a preflight free-memory check (`8192 MiB`) before exporting DICOM to avoid launching on an already-saturated console (note: this is a point-in-time preflight check, not an OS memory limit; benchmark full-resolution peak memory on your target scanner console during commissioning). Close unused console tools or wait for background reconstruction jobs to finish before rerunning.
- **`refusing to proceed because work directory ... already exists` or `output directory ... is not empty`**
  - `pride-runner` intentionally refuses to reuse a job GUID workspace so results from different runs can never mix. Launch a fresh PRIDE job (which assigns a new GUID).
- **`Enhanced MR '...' contains multiple StackID / TemporalPositionIndex` or `requires Classic MR Image Storage`**
  - Multi-stack, multi-dynamic, or multi-echo Enhanced MR series cannot be mapped unambiguously to a single 3D anatomical volume; export a single-stack 3D Enhanced MR or Classic MR series. For `qsmxt` (which requires Classic MR `allow_enhanced_mr = false`), switch PRIDE export settings to Classic MR or inspect with `apps/probe`.
- **`series lacks at least 3 distinct finite non-negative preparation times` (`qiba-msk`)**
  - `pride-runner` never silently substitutes default spin-lock (`TSL`) or `TE` values. Run `apps/probe` and `pride-runner commission dicom-probe.json` on that exam to see which DICOM tag stores preparation timing on your Philips release.
- **`FrameOfReferenceUID mismatch between DESS ... and MAPSS ...; cannot use for-identity alignment` (`qiba-msk`)**
  - The patient moved or was repositioned between DESS and MAPSS acquisitions. Re-run with `registration=rigid` in PRIDE command arguments (bounded 6-DOF NCC registration) and inspect the `S04` QC report + `qiba-msk-metrics.json` (`rigid_registration.ncc_after`) to confirm alignment quality.
- **Philips R12.2.0 consoles (no `Mipnet91x64\PrideImportExport_win_cs.exe`, ROID-only launch)**
  - `pride-launch.pl` and `pride-runner.exe` automatically detect legacy R12.2.0 invocations (`<SeriesInstanceUID>:<StudyUID>` with no `<job-guid>`), synthesize a unique `legacy-<uuid>` workspace under `G:\Pride\PrideInternalInputseries\` (printed to the per-launch `pride-launch-legacy-<timestamp>-<pid>.log`), auto-discover `G:\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe` (or `E:\Research\Pride\Tools\PrideImportExport\PrideImportExport_win_cs.exe`), export Classic MR DICOM via `-t DICOM`, stamp `ProtocolName` from `SeriesDescription` (≤ 58 chars) on private staged copies **before** pre-publish Classic MR validation so Philips's `PRIDE-<ProtocolName>` naming stays distinct across series, explicitly import results back into the scanner database via `-t IMPDicom` (logged to `<app>-work\pride-import.log`), and remove the empty synthetic output folder after verified import.
  - If `-t IMPDicom` fails (or reports an ambiguous/timed-out status), inspect `<app>-work\pride-import.log` and `<app>-work\job-summary.json` (which retains `published_file_count`, `published_series_uids`, `import_status`, and remaining file count), verify whether the series appeared in the Philips database before rerunning, and manually remove any leftover `G:\Pride\PrideInternalOutputseries\legacy-<uuid>\` folder once resolved (retained copies remain in `<app>-work\derived-dicom\` until cleaned up). Note: `pride-runner.exe gc` prunes aged completed/failed `legacy-*` input workspaces (including `<app>-work\derived-dicom\` and `job-summary.json`) and `pride-launch-legacy-*.log` files, and with `--output-root G:\Pride\PrideInternalOutputseries` also prunes aged leftover `legacy-*` output directories, so resolve any failed import before it ages past `--older-than-days`.
  - If a site installs `PrideImportExport_win_cs.exe` in a non-standard directory, set the `PRIDE_EXPORTER` system/user environment variable to an **absolute path** rather than editing `pride-launch.pl` (which would invalidate `PACKAGE-MANIFEST.txt`).
- **Derived series does not appear in the Philips database even though `pride-launch.log` succeeded**
  - Inspect the retained files in `<app>-work\derived-dicom\` alongside the Philips PRIDE framework's own import logs. `pride-runner` guarantees completed, size-verified files were copied into `PrideInternalOutputseries\<guid>`, but database import rules depend on the host PRIDE configuration.
