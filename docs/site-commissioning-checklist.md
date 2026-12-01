# Philips PRIDE Site Commissioning Checklist

Use this one-page runbook when bringing **Neurodesk PRIDE** online on a new Philips MRI scanner console or PRIDE workstation (`E:\Research\PRIDE` / `G:\Pride`). See [docs/pride-operator-guide.md](pride-operator-guide.md) for full details and troubleshooting.

> **Research Use Only:** Verify every newly deployed package on anonymized test data before using it on study exams.

---

## Stage 1 — Staging Workstation (Internet-Connected)

1. **Download the release bundle ZIP(s), `.sha256` sidecars, and the matching release source archive** from GitHub Releases (start with `neurodesk-pride-probe-<tag>-windows-x64.zip` plus your target apps). Extract the matching release tag of `neurodesk-pride` and place the downloaded bundle ZIP(s) in that extracted repository root so `.\scripts\verify-bundle.ps1` and `.\scripts\install-bundle.ps1` are available alongside them (those management scripts live in the repository rather than inside the bundle ZIPs; transfer them together with the verified bundles to the offline host).
2. **Verify every ZIP SHA-256** before copying to offline transfer media:
   ```powershell
   Get-FileHash .\neurodesk-pride-probe-<tag>-windows-x64.zip -Algorithm SHA256
   ```
   Confirm exact match with the `.sha256` file.
3. **Extract and verify `BUNDLE-MANIFEST.txt`** (from the extracted `neurodesk-pride` repository root; confirms zero tampering, required third-party notices, and expected VC++ DLL policy):
   ```powershell
   Expand-Archive -LiteralPath .\neurodesk-pride-probe-<tag>-windows-x64.zip -DestinationPath .\bundle-probe -Force
   .\scripts\verify-bundle.ps1 -Bundle .\bundle-probe
   ```

---

## Stage 2 — Phase 0 Scanner Probe (On the Philips Host)

1. **Install `probe` atomically** into `E:\Research\PRIDE`:
   ```powershell
   .\scripts\install-bundle.ps1 -Bundle .\bundle-probe -PrideRoot E:\Research\PRIDE
   ```
   Confirm `install-bundle.ps1` reports `BUNDLE-MANIFEST.txt` verified, PRIDE XML synced, and `pride-runner.exe self-check` passed.
2. **Run `Neurodesk PRIDE Scanner Probe` from the PRIDE browser** on **1 anonymized representative exam** covering your target protocols (e.g., 3D T1w, T2-FLAIR, 4D DWI, QSM magnitude+phase, or QIBA MSK DESS + MAPSS T1ρ/T2).
3. **Collect the de-identified probe report** (UIDs are remapped to `series_01`/`for_01` and free-text descriptions are omitted by default — no PHI):
   ```text
   G:\Pride\PrideInternalInputseries\<guid>\probe-work\dicom-probe.json
   ```
4. **Run the offline commissioning analyzer** (on the scanner host or staging workstation):
   ```powershell
   & G:\Pride\inlineNeurodeskProbe\pride-runner.exe commission dicom-probe.json --output commissioning-report.json
   ```
5. **Review `commissioning-report.json`** before installing downstream apps:
   - [ ] **Classic vs. Enhanced MR:** Confirm `storage_modes`, per-series diagnostics in `series_analyses[].warnings` (for multi-contrast or multi-echo warnings on the specific series you intend to replay), per-app eligibility in `app_compatibility`, and general study-level notices in `action_items` (`allow_enhanced_mr` is supported for single-stack 3D webapps and `qiba-msk`).
   - [ ] **QIBA MSK timing & registration:** Check each entry in `qiba_recommendations[]` (`suggested_role` + `recommended_timing_source`: `trigger_time` vs `echo_time` vs `inversion_time`) and top-level `recommended_qiba_registration` (`for-identity` vs `rigid`). If your scanner stores spin-lock time in a different attribute than `apps/qiba-msk/app.toml`, update `timing_source` and regenerate `QIBA_MSK.xml` before building a site bundle.
   - [ ] **Philips private scaling:** Check `qiba_recommendations[].scale_slope_varies_across_contrasts` / `series_analyses[].scale_slope_varies` (backed by `distinct_scaling_count > 1` in `dicom-probe.json`); `qiba-msk` decodes per-frame floating-point signal automatically whenever Philips private `ScaleSlope (2005,xx0E)` is present.
   - [ ] **4D DWI (`dwidenoise`):** Confirm diffusion b-values and gradient orientations are present and `dwidenoise` reports `"status": "ready"` in `app_compatibility`.

---

## Stage 3 — Offline Replay Validation (Before Live PRIDE Registration)

For each target app bundle (`synthseg`, `n4`, `brainchop`, `degibbs`, `dwidenoise`, `flames`, `totalsegmentator`, `qsmxt`, `qiba-msk`, etc.):

1. **Install the verified bundle**:
   ```powershell
   .\scripts\install-bundle.ps1 -Bundle .\bundle-<app> -PrideRoot E:\Research\PRIDE
   ```
2. **Run offline `self-check`** on the scanner host (checks free RAM budget, `PACKAGE-MANIFEST.txt`, VC++ DLL load / ONNX forward pass):
   ```powershell
   & G:\Pride\<install_dir>\pride-runner.exe self-check --manifest G:\Pride\<install_dir>\app.toml
   ```
3. **Run an offline `replay` dry-run** on an anonymized exported `DICOM_<id>` directory:
   ```powershell
   & G:\Pride\<install_dir>\pride-runner.exe replay `
       --manifest G:\Pride\<install_dir>\app.toml `
       --input-dir C:\temp\anonymized_DICOM `
       --output-dir C:\temp\replay_<app>_out
   ```
   *(For `qiba-msk` exams with distinct DESS/MAPSS `FrameOfReferenceUID`s, append `registration=rigid`.)*
4. **Inspect outputs & sign off**:
   - [ ] `C:\temp\replay_<app>_out.work\job-summary.json` shows `"status": "succeeded"` and expected `published_file_count`.
   - [ ] Derived DICOM series (`S01_IM_0001.dcm`, ...) load cleanly in the Philips console / PACS viewer with correct **Left/Right, Anterior/Posterior, Superior/Inferior** alignment against the source scan.
   - [ ] For `synthseg` / `brainchop` / `totalsegmentator` / `tumour-report` / `bison`: confirm left-hemisphere / left-side labels lie on the patient's anatomical left.
   - [ ] For `qiba-msk`: confirm `S01` cartilage labels overlay the knee cartilage, `S02`/`S03` quantitative maps display in `ms` (`RescaleSlope = 0.01`), `S04` 512×512 QC summary is readable, and `qiba-msk-metrics.json` reports expected compartment statistics.
   - [ ] For `qsmxt`: confirm `S01` susceptibility map displays in ppm (`RWVM` / `10*-6`).

---

## Stage 4 — Live PRIDE Registration & Operations

- [ ] Run a full site health audit across all installed packages (non-destructive; acquires/holds shared `.pride-lifecycle.lock`, verifies `PACKAGE-MANIFEST.txt` integrity before executing `pride-runner.exe`, checks PRIDE XML sync, runs `self-check`, flags orphan Neurodesk XMLs/staging dirs while ignoring non-Neurodesk PRIDE XMLs in `foreign_xmls`, and summarizes active/reclaimable workspaces; `-JsonOut` must be a new file outside `-PrideRoot` and `-InputRoot`):
  ```powershell
  .\scripts\audit-site.ps1 -PrideRoot E:\Research\PRIDE -JsonOut C:\temp\site-audit.json
  ```
- [ ] Confirm `E:\Research\PRIDE\packageconfiguration\<App>.xml` appears in the Philips PRIDE package menu.
- [ ] Run one live end-to-end PRIDE job on an anonymized test study and confirm the derived series re-imports into the Philips database cleanly.
- [ ] Schedule periodic workspace cleanup with `pride-runner.exe gc` (skips any job with an active `.pride-job-active` marker).
- [ ] Keep `uninstall-bundle.ps1 -App <app> -PrideRoot E:\Research\PRIDE` on hand for clean, active-job-guarded removal.
