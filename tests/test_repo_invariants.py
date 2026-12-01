"""Repository-wide cross-file invariant tests (stdlib only, no PyYAML dependency).

Guards against drift between `apps/*/app.toml`, `.github/workflows/release.yml`,
`.github/workflows/sync-webapps.yml`, `tests/e2e/in-container.ps1`, `README.md`,
and `CHANGELOG.md`.
"""

from __future__ import annotations

import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import textwrap
import tomllib
import unittest

REPO_ROOT = Path(__file__).resolve().parent.parent
APPS_DIR = REPO_ROOT / "apps"
RELEASE_YML = REPO_ROOT / ".github" / "workflows" / "release.yml"
SYNC_YML = REPO_ROOT / ".github" / "workflows" / "sync-webapps.yml"
IN_CONTAINER_PS1 = REPO_ROOT / "tests" / "e2e" / "in-container.ps1"
README_MD = REPO_ROOT / "README.md"
CHANGELOG_MD = REPO_ROOT / "CHANGELOG.md"


def load_all_manifests() -> dict[str, dict]:
    manifests: dict[str, dict] = {}
    for app_dir in sorted(APPS_DIR.iterdir()):
        if not app_dir.is_dir():
            continue
        manifest_path = app_dir / "app.toml"
        if not manifest_path.is_file():
            raise AssertionError(f"App directory missing app.toml: {app_dir}")
        with manifest_path.open("rb") as fh:
            data = tomllib.load(fh)
        manifests[app_dir.name] = data
    return manifests


def extract_yaml_run_block(yaml_text: str, step_name_substring: str) -> str:
    """Extract a `run: |` block for a named workflow step using stdlib only."""
    lines = yaml_text.splitlines()
    for idx, line in enumerate(lines):
        if step_name_substring in line and "name:" in line:
            for j in range(idx + 1, len(lines)):
                m = re.match(r"^(\s*)run:\s*\|\s*$", lines[j])
                if m:
                    base_indent = len(m.group(1))
                    body: list[str] = []
                    for k in range(j + 1, len(lines)):
                        cur = lines[k]
                        if cur.strip() == "":
                            body.append("")
                            continue
                        cur_indent = len(cur) - len(cur.lstrip(" "))
                        if cur_indent <= base_indent:
                            break
                        body.append(cur)
                    return textwrap.dedent("\n".join(body)) + "\n"
            raise AssertionError(f"Found step {step_name_substring!r} without `run: |` block")
    raise AssertionError(f"Step containing {step_name_substring!r} not found")


class RepoInvariantsTest(unittest.TestCase):
    def test_app_manifests_are_unique_and_well_formed(self) -> None:
        manifests = load_all_manifests()
        self.assertGreaterEqual(len(manifests), 15)

        seen_install_dirs: dict[str, str] = {}
        seen_work_dirs: dict[str, str] = {}
        seen_xml_names: dict[str, str] = {}

        for dir_name, data in manifests.items():
            self.assertEqual(data.get("id"), dir_name, f"apps/{dir_name}/app.toml id mismatch")
            pride = data.get("pride", {})
            install_dir = pride.get("install_dir", "")
            work_dir = pride.get("work_dir_name", "")
            self.assertTrue(install_dir, f"{dir_name} missing pride.install_dir")
            self.assertTrue(work_dir, f"{dir_name} missing pride.work_dir_name")
            self.assertNotIn(
                install_dir.lower(),
                seen_install_dirs,
                f"duplicate install_dir {install_dir!r} for {dir_name}",
            )
            seen_install_dirs[install_dir.lower()] = dir_name
            self.assertNotIn(
                work_dir.lower(),
                seen_work_dirs,
                f"duplicate work_dir_name {work_dir!r} for {dir_name}",
            )
            seen_work_dirs[work_dir.lower()] = dir_name

            xmls = sorted((APPS_DIR / dir_name).glob("*.xml"))
            self.assertEqual(
                len(xmls), 1, f"apps/{dir_name} must contain exactly 1 PRIDE XML, found {xmls}"
            )
            xml_lower = xmls[0].name.lower()
            self.assertNotIn(
                xml_lower,
                seen_xml_names,
                f"duplicate PRIDE XML filename {xmls[0].name!r} for {dir_name}",
            )
            seen_xml_names[xml_lower] = dir_name

    def test_release_workflow_and_in_container_cover_all_apps(self) -> None:
        manifests = load_all_manifests()
        all_app_ids = set(manifests.keys())
        container_app_ids = all_app_ids - {"probe"}
        vc_app_ids = {
            app_id
            for app_id, data in manifests.items()
            if data.get("packaging", {}).get("requires_vc_runtime", False)
        }

        release_text = RELEASE_YML.read_text(encoding="utf-8")
        m_all = re.search(r'ALL_APPS="([^"]+)"', release_text)
        self.assertIsNotNone(m_all, "release.yml missing ALL_APPS allowlist")
        assert m_all is not None
        release_all_apps = set(m_all.group(1).split())
        self.assertEqual(
            release_all_apps,
            all_app_ids,
            "release.yml ALL_APPS must match apps/* directories exactly",
        )

        m_vc = re.search(r"\$VcApps\s*=\s*@\(([^)]+)\)", release_text)
        self.assertIsNotNone(m_vc, "release.yml missing $VcApps array")
        assert m_vc is not None
        release_vc_apps = set(re.findall(r"'([a-z0-9-]+)'", m_vc.group(1)))
        self.assertEqual(
            release_vc_apps,
            vc_app_ids,
            "release.yml $VcApps must match packaging.requires_vc_runtime=true manifests",
        )

        m_checks = re.search(
            r"\$AllContainerChecks\s*=\s*@\((.*?)\n\s*\)", release_text, flags=re.DOTALL
        )
        self.assertIsNotNone(m_checks, "release.yml missing $AllContainerChecks")
        assert m_checks is not None
        release_container_apps = set(re.findall(r"App\s*=\s*'([a-z0-9-]+)'", m_checks.group(1)))
        self.assertEqual(
            release_container_apps,
            container_app_ids,
            "release.yml $AllContainerChecks must cover every non-probe app",
        )

        ic_text = IN_CONTAINER_PS1.read_text(encoding="utf-8")
        m_vs = re.search(r"\[ValidateSet\(([^)]+)\)\]\s*\n\s*\[string\]\$App", ic_text)
        self.assertIsNotNone(m_vs, "in-container.ps1 missing $App ValidateSet")
        assert m_vs is not None
        ic_valid_apps = set(re.findall(r"'([a-z0-9-]+)'", m_vs.group(1)))
        self.assertEqual(
            ic_valid_apps,
            container_app_ids,
            "in-container.ps1 $App ValidateSet must cover every non-probe app",
        )

        m_pkg_map = re.search(
            r"\$PackageDirMap\s*=\s*@\{(.*?)\}", ic_text, flags=re.DOTALL
        )
        self.assertIsNotNone(m_pkg_map, "in-container.ps1 missing $PackageDirMap")
        assert m_pkg_map is not None
        pkg_map = dict(
            re.findall(r"'([a-z0-9-]+)'\s*=\s*'([^']+)'", m_pkg_map.group(1))
        )
        self.assertEqual(set(pkg_map.keys()), container_app_ids)
        for app_id, mapped_dir in pkg_map.items():
            expected_dir = manifests[app_id]["pride"]["install_dir"]
            self.assertEqual(
                mapped_dir,
                expected_dir,
                f"in-container.ps1 $PackageDirMap['{app_id}'] drifted from app.toml install_dir",
            )

    def test_docs_and_changelog_list_every_app(self) -> None:
        manifests = load_all_manifests()
        all_app_ids = set(manifests.keys())

        # Extract the exact app table under README.md `## Applications & Rollout Status`.
        readme_lines = README_MD.read_text(encoding="utf-8").splitlines()
        in_readme_section = False
        readme_app_ids: list[str] = []
        for line in readme_lines:
            if line.strip() == "## Applications & Rollout Status":
                in_readme_section = True
                continue
            if in_readme_section and line.startswith("## "):
                break
            if in_readme_section:
                m = re.match(r"^\|\s*`apps/([a-z0-9-]+)`\s*\|", line)
                if m:
                    readme_app_ids.append(m.group(1))
        self.assertEqual(
            len(readme_app_ids),
            len(set(readme_app_ids)),
            f"README.md Applications table has duplicate app rows: {readme_app_ids}",
        )
        self.assertEqual(
            set(readme_app_ids),
            all_app_ids,
            "README.md Applications & Rollout Status table must match apps/* exactly",
        )

        # Extract the exact bundle table from CHANGELOG.md (`| App ID | ...`).
        changelog_lines = CHANGELOG_MD.read_text(encoding="utf-8").splitlines()
        in_changelog_table = False
        changelog_app_ids: list[str] = []
        for line in changelog_lines:
            stripped = line.strip()
            if not in_changelog_table:
                if stripped.startswith("| App ID |"):
                    in_changelog_table = True
                continue
            if not stripped.startswith("|"):
                break
            if stripped.startswith("| :---"):
                continue
            m = re.match(r"^\|\s*`([a-z0-9-]+)`\s*\|", stripped)
            self.assertIsNotNone(
                m, f"Unexpected non-app row inside CHANGELOG.md bundle table: {line!r}"
            )
            assert m is not None
            changelog_app_ids.append(m.group(1))
        self.assertEqual(
            len(changelog_app_ids),
            len(set(changelog_app_ids)),
            f"CHANGELOG.md bundle table has duplicate app rows: {changelog_app_ids}",
        )
        self.assertEqual(
            set(changelog_app_ids),
            all_app_ids,
            "CHANGELOG.md bundle table must match apps/* exactly",
        )

    def test_release_dockerfile_uses_forward_slash_windows_paths(self) -> None:
        release_text = RELEASE_YML.read_text(encoding="utf-8")
        self.assertIn("COPY vc_redist_2019.x64.exe C:/vc_redist_2019.x64.exe", release_text)
        self.assertIn("COPY install-vc2019.ps1 C:/install-vc2019.ps1", release_text)
        self.assertIn("File C:/install-vc2019.ps1", release_text)
        self.assertNotRegex(release_text, r"COPY\s+\S+\s+C:\\")

    def test_sync_webapps_workflow_forwards_updated_apps_filter(self) -> None:
        sync_text = SYNC_YML.read_text(encoding="utf-8")
        self.assertIn("UPDATED_APPS=", sync_text)
        self.assertIn('-f "apps=${UPDATED_APPS}"', sync_text)

    def test_release_resolve_target_and_publish_guard_behavior(self) -> None:
        bash = shutil.which("bash")
        if bash is None:
            self.skipTest("bash not available on this platform")

        release_text = RELEASE_YML.read_text(encoding="utf-8")
        resolve_script = extract_yaml_run_block(release_text, "Resolve and validate release target tag")

        cases = [
            ("branch", "main", "", "", True, ""),
            ("branch", "main", "", "qiba-msk, synthsr, qiba-msk", True, "qiba-msk,synthsr"),
            ("branch", "main", "v0.1.0", "", True, ""),
            ("branch", "main", "v0.1.0", "qiba-msk", False, None),
            ("tag", "v0.1.0", "", "qiba-msk", False, None),
            ("branch", "main", "", "probe qsmxt", False, None),
            ("branch", "main", "", "probe\nunknown", False, None),
            ("branch", "main", "", "\nprobe", False, None),
            ("branch", "main", "", "probe\r\nqsmxt", False, None),
            ("branch", "main", "", "qiba-msk,", False, None),
            ("branch", "main", "", ",qiba-msk", False, None),
            ("branch", "main", "", "qiba-msk,,probe", False, None),
            ("branch", "main", "", "Probe", False, None),
            ("branch", "main", "", "not-an-app", False, None),
        ]
        for ref_type, ref_name, in_tag, in_apps, expect_ok, expect_sel in cases:
            with tempfile.NamedTemporaryFile("w", delete=False) as out:
                out_path = out.name
            try:
                env = dict(os.environ)
                env.update(
                    {
                        "GITHUB_REF_TYPE": ref_type,
                        "GITHUB_REF_NAME": ref_name,
                        "INPUT_TAG": in_tag,
                        "INPUT_APPS": in_apps,
                        "GITHUB_OUTPUT": out_path,
                    }
                )
                proc = subprocess.run(
                    [bash, "-c", resolve_script],
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if expect_ok:
                    self.assertEqual(
                        proc.returncode,
                        0,
                        f"resolve-target failed for {(ref_type, in_tag, in_apps)!r}: {proc.stderr}",
                    )
                    kv = dict(
                        line.split("=", 1)
                        for line in Path(out_path).read_text(encoding="utf-8").splitlines()
                        if "=" in line
                    )
                    self.assertEqual(kv.get("selected_apps"), expect_sel)
                else:
                    self.assertNotEqual(
                        proc.returncode,
                        0,
                        f"resolve-target unexpectedly succeeded for {(ref_type, in_tag, in_apps)!r}",
                    )
            finally:
                Path(out_path).unlink(missing_ok=True)

        # Execute the real publish-release step extracted from release.yml with stubbed git/gh
        # binaries so any drift in the workflow guard itself is caught directly.
        publish_script = extract_yaml_run_block(
            release_text, "Re-verify tag commit, bundle SHA-256 sidecars, and publish GitHub Release"
        )
        if shutil.which("sha256sum") is None:
            self.skipTest("sha256sum not available on this platform")

        head_sha = "0123456789abcdef0123456789abcdef01234567"
        publish_cases = [
            (
                "valid",
                "v0.1.0",
                f"publish_tag=v0.1.0\r\ncommit_sha={head_sha}\r\nselected_apps=\r\n",
                False,
                False,
                True,
            ),
            (
                "non_empty_selected_apps",
                "v0.1.0",
                f"publish_tag=v0.1.0\r\ncommit_sha={head_sha}\r\nselected_apps=probe\r\n",
                False,
                False,
                False,
            ),
            (
                "missing_selected_apps",
                "v0.1.0",
                f"publish_tag=v0.1.0\r\ncommit_sha={head_sha}\r\n",
                False,
                False,
                False,
            ),
            (
                "duplicate_selected_apps_mixed",
                "v0.1.0",
                f"publish_tag=v0.1.0\r\ncommit_sha={head_sha}\r\nselected_apps=\r\nselected_apps=probe\r\n",
                False,
                False,
                False,
            ),
            (
                "duplicate_selected_apps_empty",
                "v0.1.0",
                f"publish_tag=v0.1.0\r\ncommit_sha={head_sha}\r\nselected_apps=\r\nselected_apps=\r\n",
                False,
                False,
                False,
            ),
            (
                "commit_sha_mismatch",
                "v0.1.0",
                "publish_tag=v0.1.0\r\ncommit_sha=deadbeefdeadbeefdeadbeefdeadbeefdeadbeef\r\nselected_apps=\r\n",
                False,
                False,
                False,
            ),
            (
                "tag_mismatch",
                "v0.1.0",
                f"publish_tag=v0.2.0\r\ncommit_sha={head_sha}\r\nselected_apps=\r\n",
                False,
                False,
                False,
            ),
            (
                "corrupted_sidecar_sha256",
                "v0.1.0",
                f"publish_tag=v0.1.0\r\ncommit_sha={head_sha}\r\nselected_apps=\r\n",
                True,
                False,
                False,
            ),
            (
                "release_already_exists",
                "v0.1.0",
                f"publish_tag=v0.1.0\r\ncommit_sha={head_sha}\r\nselected_apps=\r\n",
                False,
                True,
                False,
            ),
        ]

        for (
            case_name,
            pub_tag,
            meta_content,
            corrupt_sha,
            release_exists,
            should_pass,
        ) in publish_cases:
            with tempfile.TemporaryDirectory() as tmpdir:
                tmp = Path(tmpdir)
                stub_bin = tmp / "bin"
                stub_bin.mkdir()
                bundles_dir = tmp / "release-bundles"
                bundles_dir.mkdir()
                gh_log = tmp / "gh-create.log"

                zip_path = bundles_dir / "neurodesk-pride-probe-windows-x64.zip"
                zip_bytes = b"PK\x05\x06" + b"\x00" * 18
                zip_path.write_bytes(zip_bytes)
                digest = (
                    "0" * 64 if corrupt_sha else hashlib.sha256(zip_bytes).hexdigest()
                )
                (bundles_dir / f"{zip_path.name}.sha256").write_text(
                    f"{digest}  {zip_path.name}\n", encoding="ascii"
                )
                (bundles_dir / "RELEASE-METADATA.txt").write_bytes(
                    meta_content.encode("ascii")
                )

                git_stub = stub_bin / "git"
                git_stub.write_text(
                    "#!/bin/sh\n"
                    'if [ "$1" = "rev-parse" ] && [ "$2" = "HEAD" ]; then\n'
                    '  printf "%s\\n" "$STUB_GIT_HEAD"\n'
                    "  exit 0\n"
                    "fi\n"
                    'echo "unexpected git invocation: $*" >&2\n'
                    "exit 2\n",
                    encoding="ascii",
                )
                git_stub.chmod(git_stub.stat().st_mode | stat.S_IXUSR)

                gh_stub = stub_bin / "gh"
                gh_stub.write_text(
                    "#!/bin/sh\n"
                    'if [ "$1" = "release" ] && [ "$2" = "view" ]; then\n'
                    '  if [ "${STUB_GH_VIEW_EXISTS:-0}" = "1" ]; then exit 0; else exit 1; fi\n'
                    "fi\n"
                    'if [ "$1" = "release" ] && [ "$2" = "create" ]; then\n'
                    '  printf "%s\\n" "$*" >> "$STUB_GH_LOG"\n'
                    "  exit 0\n"
                    "fi\n"
                    'echo "unexpected gh invocation: $*" >&2\n'
                    "exit 2\n",
                    encoding="ascii",
                )
                gh_stub.chmod(gh_stub.stat().st_mode | stat.S_IXUSR)

                env = dict(os.environ)
                env.update(
                    {
                        "PATH": f"{stub_bin}{os.pathsep}{env.get('PATH', '')}",
                        "PUBLISH_TAG": pub_tag,
                        "GITHUB_REPOSITORY": "neurodesk/pride",
                        "GH_TOKEN": "test-token",
                        "STUB_GIT_HEAD": head_sha,
                        "STUB_GH_VIEW_EXISTS": "1" if release_exists else "0",
                        "STUB_GH_LOG": str(gh_log),
                    }
                )
                proc = subprocess.run(
                    [bash, "-c", publish_script],
                    cwd=tmp,
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                if should_pass:
                    self.assertEqual(
                        proc.returncode,
                        0,
                        f"publish-release case {case_name!r} failed: {proc.stderr}",
                    )
                    self.assertTrue(
                        gh_log.is_file(),
                        f"publish-release case {case_name!r} did not invoke gh release create",
                    )
                    self.assertIn(f"release create {pub_tag} ", gh_log.read_text(encoding="utf-8"))
                else:
                    self.assertNotEqual(
                        proc.returncode,
                        0,
                        f"publish-release case {case_name!r} unexpectedly passed",
                    )
                    self.assertFalse(
                        gh_log.exists(),
                        f"publish-release case {case_name!r} invoked gh release create despite failure",
                    )


if __name__ == "__main__":
    unittest.main()
