"""Unit tests for scripts/sync_webapps.py (offline, stdlib unittest only)."""

from __future__ import annotations

import hashlib
import io
import json
from pathlib import Path
import shutil
import stat
import sys
import tempfile
import tomllib
import unittest
import urllib.request
import zipfile

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

import sync_webapps as sw  # noqa: E402


def _make_zip_bytes(entries: list[tuple[str, bytes, int | None]]) -> bytes:
    """Create an in-memory ZIP archive with optional Unix mode per entry."""
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, data, mode in entries:
            info = zipfile.ZipInfo(name)
            if mode is not None:
                info.external_attr = (mode & 0xFFFF) << 16
            zf.writestr(info, data)
    return buf.getvalue()


class FakeGitHubClient:
    """Offline stand-in for GitHubClient used in end-to-end sync tests."""

    def __init__(
        self,
        tags_by_prefix: dict[str, list[str]],
        releases_by_tag: dict[str, dict | None],
        texts_by_url: dict[str, str],
        blobs_by_url: dict[str, bytes],
    ) -> None:
        self._tags = tags_by_prefix
        self._releases = releases_by_tag
        self._texts = texts_by_url
        self._blobs = blobs_by_url

    def list_matching_tags(self, repo: str, tag_prefix: str) -> list[str]:
        return list(self._tags.get(tag_prefix, []))

    def get_release_by_tag(self, repo: str, tag: str) -> dict | None:
        return self._releases.get(tag)

    def download_text(self, url: str, max_bytes: int = sw.MAX_SIDECAR_BYTES) -> str:
        if url not in self._texts:
            raise sw.SyncError(f"Unexpected text download URL: {url}")
        return self._texts[url]

    def download_to_file(self, url: str, dest: Path, max_bytes: int = sw.MAX_DOWNLOAD_BYTES) -> str:
        if url not in self._blobs:
            raise sw.SyncError(f"Unexpected blob download URL: {url}")
        blob = self._blobs[url]
        dest.write_bytes(blob)
        return hashlib.sha256(blob).hexdigest().lower()


class TestSyncWebapps(unittest.TestCase):
    """Tests covering discovery, version selection, security, ZIP inspection, and TOML edits."""

    def test_discover_real_repo_apps(self) -> None:
        tracked = sw.discover_tracked_apps(REPO_ROOT / "apps")
        by_id = {a.app_id: a for a in tracked}
        self.assertEqual(
            set(by_id.keys()),
            {
                "bison",
                "brain-extraction",
                "brainchop",
                "degibbs",
                "dwidenoise",
                "flames",
                "musclemap",
                "n4",
                "synthseg",
                "synthsr",
                "totalsegmentator",
                "tumour-report",
            },
        )
        self.assertEqual(by_id["flames"].tag_prefix, "white-matter-lesions")
        self.assertEqual(by_id["flames"].asset_prefix, "flames")
        self.assertEqual(by_id["synthsr"].archive_layout, "flat")
        self.assertEqual(by_id["totalsegmentator"].archive_layout, "single-top-dir")
        # Required notices come directly from [packaging] in app.toml (stripped of <subdir>/).
        self.assertIn("app/wasm/LICENSE", by_id["brain-extraction"].required_notices)
        self.assertIn("licenses/onnxruntime/LICENSE", by_id["musclemap"].required_notices)
        self.assertIn("licenses/node/LICENSE", by_id["degibbs"].required_notices)
        self.assertIn("licenses/node/LICENSE", by_id["dwidenoise"].required_notices)
        self.assertIn("THIRD_PARTY_NOTICES.md", by_id["synthsr"].required_notices)
        self.assertIn("models/models/LICENCE-BISON.txt", by_id["bison"].required_notices)
        self.assertIn("models/templates/COPYING", by_id["bison"].required_notices)
        self.assertIn("licenses/onnxruntime/LICENSE", by_id["tumour-report"].required_notices)

    def test_select_latest_tag_numeric_ordering_and_no_downgrade(self) -> None:
        tags = [
            "synthseg-v0.9.20261119",
            "synthseg-v0.10.20261119",
            "synthseg-v0.11.20261119",
            "synthseg-v0.12.20261125-rc1",
            "synthseg-v0.11.20261120",
            "synthseg-extra-v9.9.9",
        ]
        selected = sw.select_latest_tag(tags, "synthseg", (0, 11, 20261119))
        self.assertEqual(selected, ("synthseg-v0.11.20261120", (0, 11, 20261120)))
        # Already on or ahead of latest -> None (never downgrade)
        self.assertIsNone(sw.select_latest_tag(tags, "synthseg", (0, 11, 20261120)))
        self.assertIsNone(sw.select_latest_tag(tags, "synthseg", (1, 0, 0)))

    def test_redirect_handler_blocks_disallowed_hosts_and_strips_auth(self) -> None:
        handler = sw._RestrictedRedirectHandler(sw.ALLOWED_DOWNLOAD_HOSTS, strip_auth=True)
        req = urllib.request.Request(
            "https://github.com/neurodesk/webapps/releases/download/t/a.zip",
            headers={"Authorization": "Bearer secret-token"},
        )
        # Disallowed host rejected
        with self.assertRaises(sw.SyncError):
            handler.redirect_request(req, None, 302, "Found", {}, "https://evil.example/a.zip")
        # Plain HTTP downgrade rejected
        with self.assertRaises(sw.SyncError):
            handler.redirect_request(req, None, 302, "Found", {}, "http://github.com/a.zip")
        # Allowed redirect strips Authorization header
        redirected = handler.redirect_request(
            req,
            None,
            302,
            "Found",
            {},
            "https://objects.githubusercontent.com/bucket/a.zip",
        )
        self.assertNotIn("Authorization", redirected.headers)
        self.assertNotIn("Authorization", redirected.unredirected_hdrs)

    def test_sidecar_and_validation_reports(self) -> None:
        sha = "a" * 64
        self.assertEqual(
            sw.parse_sha256_sidecar(f"{sha}  app-0.2.0-windows-x64.zip\r\n", "app-0.2.0-windows-x64.zip"),
            sha,
        )
        with self.assertRaises(sw.SyncError):
            sw.parse_sha256_sidecar(f"{sha}  other.zip\n", "app-0.2.0-windows-x64.zip")

        # Node/TS format
        sw.verify_validation_report(
            f"PASS windows-x64\narchive_sha256={sha}\nself_check={{}}\n",
            "totalsegmentator-0.2.0-windows-x64.zip",
            sha,
        )
        # Rust synthsr format
        sw.verify_validation_report(
            f"archive: synthsr-0.7.0-windows-x64.zip\nsha256: {sha}\nextracted package: ok\npackaged CPU inference: ok\n",
            "synthsr-0.7.0-windows-x64.zip",
            sha,
        )
        # Mismatched SHA rejected
        with self.assertRaises(sw.SyncError):
            sw.verify_validation_report(
                f"PASS windows-x64\narchive_sha256={'b' * 64}\n",
                "totalsegmentator-0.2.0-windows-x64.zip",
                sha,
            )
        # Conflicting duplicate archive_sha256 lines rejected
        with self.assertRaises(sw.SyncError):
            sw.verify_validation_report(
                f"PASS windows-x64\narchive_sha256={sha}\narchive_sha256={'b' * 64}\n",
                "totalsegmentator-0.2.0-windows-x64.zip",
                sha,
            )
        # Failing report rejected
        with self.assertRaises(sw.SyncError):
            sw.verify_validation_report("FAIL windows-x64\n", "totalsegmentator-0.2.0-windows-x64.zip", sha)

    def test_inspect_zip_single_top_dir_and_flat_layouts(self) -> None:
        by_id = {a.app_id: a for a in sw.discover_tracked_apps(REPO_ROOT / "apps")}
        with tempfile.TemporaryDirectory() as tmp:
            exe_bytes = b"MZ-fake-totalseg-exe"
            expected_exe_sha = hashlib.sha256(exe_bytes).hexdigest()
            ts_zip = Path(tmp) / "ts.zip"
            ts_zip.write_bytes(
                _make_zip_bytes(
                    [
                        ("totalsegmentator-0.2.0-windows-x64/totalsegmentator.exe", exe_bytes, None),
                        ("totalsegmentator-0.2.0-windows-x64/LICENSE", b"Apache-2.0", None),
                        ("totalsegmentator-0.2.0-windows-x64/NOTICE", b"Notice", None),
                        ("totalsegmentator-0.2.0-windows-x64/licenses/node/LICENSE", b"MIT", None),
                        ("totalsegmentator-0.2.0-windows-x64/licenses/onnxruntime/LICENSE", b"MIT", None),
                        ("totalsegmentator-0.2.0-windows-x64/licenses/npm/THIRD_PARTY.txt", b"Deps", None),
                    ]
                )
            )
            self.assertEqual(
                sw.inspect_zip_and_hash_executable(
                    ts_zip,
                    "totalsegmentator",
                    "totalsegmentator/totalsegmentator.exe",
                    "single-top-dir",
                    required_notices=by_id["totalsegmentator"].required_notices,
                ),
                expected_exe_sha,
            )

            sr_bytes = b"MZ-fake-synthsr-exe"
            sr_zip = Path(tmp) / "sr.zip"
            sr_zip.write_bytes(
                _make_zip_bytes(
                    [
                        ("synthsr.exe", sr_bytes, None),
                        ("LICENSE", b"Apache-2.0", None),
                        ("NOTICE", b"Notice", None),
                        ("THIRD_PARTY_NOTICES.md", b"Deps", None),
                    ]
                )
            )
            self.assertEqual(
                sw.inspect_zip_and_hash_executable(
                    sr_zip,
                    "synthsr",
                    "synthsr/synthsr.exe",
                    "flat",
                    required_notices=by_id["synthsr"].required_notices,
                ),
                hashlib.sha256(sr_bytes).hexdigest(),
            )

    def test_inspect_zip_rejects_traversal_symlinks_collisions_and_missing_notices(self) -> None:
        cases = [
            (
                "traversal",
                [("../evil.exe", b"x", None)],
                "flat",
            ),
            (
                "backslash",
                [("top\\n4.exe", b"x", None)],
                "single-top-dir",
            ),
            (
                "absolute",
                [("/n4.exe", b"x", None)],
                "flat",
            ),
            (
                "drive_prefix",
                [("C:n4.exe", b"x", None)],
                "flat",
            ),
            (
                "symlink",
                [
                    ("top/n4.exe", b"target", stat.S_IFLNK | 0o777),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                ],
                "single-top-dir",
            ),
            (
                "case_collision",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/license", b"L2", None),
                    ("top/NOTICE", b"N", None),
                ],
                "single-top-dir",
            ),
            (
                "file_dir_case_collision",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                    ("top/data", b"file", None),
                    ("top/DATA/inside.txt", b"nested", None),
                ],
                "single-top-dir",
            ),
            (
                "trailing_dot",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                    ("top/foo.", b"x", None),
                ],
                "single-top-dir",
            ),
            (
                "trailing_space",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                    ("top/foo ", b"x", None),
                ],
                "single-top-dir",
            ),
            (
                "windows_reserved_name",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                    ("top/CON.txt", b"x", None),
                ],
                "single-top-dir",
            ),
            (
                "windows_superscript_reserved_name",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                    ("top/COM\u00b9.txt", b"x", None),
                ],
                "single-top-dir",
            ),
            (
                "windows_invalid_question_mark",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                    ("top/notes?.txt", b"x", None),
                ],
                "single-top-dir",
            ),
            (
                "misplaced_nested_exe",
                [
                    ("top/sub/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"N", None),
                ],
                "single-top-dir",
            ),
            (
                "missing_notice",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                ],
                "single-top-dir",
            ),
            (
                "empty_notice",
                [
                    ("top/n4.exe", b"x", None),
                    ("top/LICENSE", b"L", None),
                    ("top/NOTICE", b"", None),
                ],
                "single-top-dir",
            ),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            for label, entries, layout in cases:
                with self.subTest(case=label):
                    zp = Path(tmp) / f"{label}.zip"
                    zp.write_bytes(_make_zip_bytes(entries))
                    with self.assertRaises(sw.SyncError):
                        sw.inspect_zip_and_hash_executable(zp, "n4", "n4/n4.exe", layout)

    def test_surgical_toml_rewrite_preserves_other_assets_and_crlf(self) -> None:
        original = (REPO_ROOT / "apps" / "n4" / "app.toml").read_text(encoding="utf-8")
        crlf_original = original.replace("\n", "\r\n")
        new_url = "https://github.com/neurodesk/webapps/releases/download/n4-v0.7.20261201/n4-0.7.20261201-windows-x64.zip"
        new_arch = "1" * 64
        new_file = "2" * 64

        updated = sw.rewrite_manifest_asset_pins(crlf_original, "n4-cli", new_url, new_arch, new_file)
        self.assertIn("\r\n", updated)
        self.assertNotIn("\n", updated.replace("\r\n", ""))
        parsed_before = tomllib.loads(crlf_original)
        parsed_after = tomllib.loads(updated)
        self.assertEqual(parsed_after["assets"][0]["source_url"], new_url)
        self.assertEqual(parsed_after["assets"][0]["archive_sha256"], new_arch)
        self.assertEqual(parsed_after["assets"][0]["file_sha256"], new_file)
        # dcm2niix asset must remain completely unchanged
        self.assertEqual(parsed_after["assets"][1], parsed_before["assets"][1])

    def test_end_to_end_check_pending_and_apply(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            apps_dir = Path(tmp) / "apps"
            n4_dir = apps_dir / "n4"
            n4_dir.mkdir(parents=True)
            shutil.copy2(REPO_ROOT / "apps" / "n4" / "app.toml", n4_dir / "app.toml")

            exe_bytes = b"MZ-new-n4-executable"
            exe_sha = hashlib.sha256(exe_bytes).hexdigest()
            zip_bytes = _make_zip_bytes(
                [
                    ("n4-0.7.20261201-windows-x64/n4.exe", exe_bytes, None),
                    ("n4-0.7.20261201-windows-x64/LICENSE", b"Apache-2.0", None),
                    ("n4-0.7.20261201-windows-x64/NOTICE", b"Notice", None),
                ]
            )
            zip_sha = hashlib.sha256(zip_bytes).hexdigest()
            zip_name = "n4-0.7.20261201-windows-x64.zip"
            tag = "n4-v0.7.20261201"
            base = f"https://github.com/neurodesk/webapps/releases/download/{tag}"

            # 1. Pending release (tag exists, windows zip missing) -> exit 3
            pending_client = FakeGitHubClient(
                tags_by_prefix={"n4": ["n4-v0.6.20261119", tag]},
                releases_by_tag={tag: {"draft": False, "prerelease": False, "assets": []}},
                texts_by_url={},
                blobs_by_url={},
            )
            buf = io.StringIO()
            old_stdout = sys.stdout
            try:
                sys.stdout = buf
                rc = sw.main(["--check", "--apps-dir", str(apps_dir), "--json"], client=pending_client)
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc, 3)
            parsed = json.loads(buf.getvalue())
            self.assertEqual(parsed["results"][0]["status"], "pending")

            # 1b. API digest mismatch against .sha256 sidecar -> exit 1 (fail closed)
            bad_digest_release = {
                "draft": False,
                "prerelease": False,
                "assets": [
                    {
                        "name": zip_name,
                        "digest": f"sha256:{'0' * 64}",
                        "browser_download_url": f"{base}/{zip_name}",
                    },
                    {
                        "name": f"{zip_name}.sha256",
                        "browser_download_url": f"{base}/{zip_name}.sha256",
                    },
                    {
                        "name": f"{zip_name}.validation.txt",
                        "browser_download_url": f"{base}/{zip_name}.validation.txt",
                    },
                ],
            }
            bad_digest_client = FakeGitHubClient(
                tags_by_prefix={"n4": ["n4-v0.6.20261119", tag]},
                releases_by_tag={tag: bad_digest_release},
                texts_by_url={
                    f"{base}/{zip_name}.sha256": f"{zip_sha}  {zip_name}\n",
                    f"{base}/{zip_name}.validation.txt": f"PASS windows-x64\narchive_sha256={zip_sha}\n",
                },
                blobs_by_url={},
            )
            try:
                sys.stdout = io.StringIO()
                rc_bad = sw.main(["--check", "--apps-dir", str(apps_dir)], client=bad_digest_client)
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc_bad, 1)

            # 1c. Missing GitHub API digest -> exit 1 (fail closed; never silently drop to two-way)
            missing_digest_release = {
                "draft": False,
                "prerelease": False,
                "assets": [
                    {
                        "name": zip_name,
                        "browser_download_url": f"{base}/{zip_name}",
                    },
                    {
                        "name": f"{zip_name}.sha256",
                        "browser_download_url": f"{base}/{zip_name}.sha256",
                    },
                    {
                        "name": f"{zip_name}.validation.txt",
                        "browser_download_url": f"{base}/{zip_name}.validation.txt",
                    },
                ],
            }
            missing_digest_client = FakeGitHubClient(
                tags_by_prefix={"n4": ["n4-v0.6.20261119", tag]},
                releases_by_tag={tag: missing_digest_release},
                texts_by_url={
                    f"{base}/{zip_name}.sha256": f"{zip_sha}  {zip_name}\n",
                    f"{base}/{zip_name}.validation.txt": f"PASS windows-x64\narchive_sha256={zip_sha}\n",
                },
                blobs_by_url={},
            )
            try:
                sys.stdout = io.StringIO()
                rc_missing = sw.main(["--check", "--apps-dir", str(apps_dir)], client=missing_digest_client)
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc_missing, 1)

            # 2. Ready release -> --check returns exit 2, even if a newer tag v0.8.20261202 is still pending
            newer_pending_tag = "n4-v0.8.20261202"
            ready_release = {
                "draft": False,
                "prerelease": False,
                "assets": [
                    {
                        "name": zip_name,
                        "digest": f"sha256:{zip_sha}",
                        "browser_download_url": f"{base}/{zip_name}",
                    },
                    {
                        "name": f"{zip_name}.sha256",
                        "browser_download_url": f"{base}/{zip_name}.sha256",
                    },
                    {
                        "name": f"{zip_name}.validation.txt",
                        "browser_download_url": f"{base}/{zip_name}.validation.txt",
                    },
                ],
            }
            ready_client = FakeGitHubClient(
                tags_by_prefix={"n4": ["n4-v0.6.20261119", tag, newer_pending_tag]},
                releases_by_tag={
                    tag: ready_release,
                    newer_pending_tag: {"draft": False, "prerelease": False, "assets": []},
                },
                texts_by_url={
                    f"{base}/{zip_name}.sha256": f"{zip_sha}  {zip_name}\n",
                    f"{base}/{zip_name}.validation.txt": f"PASS windows-x64\narchive_sha256={zip_sha}\n",
                },
                blobs_by_url={f"{base}/{zip_name}": zip_bytes},
            )
            buf_check = io.StringIO()
            try:
                sys.stdout = buf_check
                rc_check = sw.main(["--check", "--apps-dir", str(apps_dir), "--json"], client=ready_client)
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc_check, 2)
            parsed_check = json.loads(buf_check.getvalue())
            self.assertEqual(parsed_check["results"][0]["latest_tag"], tag)
            self.assertIn(newer_pending_tag, parsed_check["results"][0]["detail"])

            # 3. --apply updates app.toml cleanly to verified tag and returns exit 0
            apply_args = ["--apply", "--apps-dir", str(apps_dir)]
            debug_runner = REPO_ROOT / "target" / "debug" / "pride-runner"
            if debug_runner.is_file():
                apply_args.extend(["--runner", str(debug_runner)])
            try:
                sys.stdout = io.StringIO()
                rc_apply = sw.main(apply_args, client=ready_client)
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc_apply, 0)

            updated_doc = tomllib.loads((n4_dir / "app.toml").read_text(encoding="utf-8"))
            self.assertEqual(updated_doc["assets"][0]["source_url"], f"{base}/{zip_name}")
            self.assertEqual(updated_doc["assets"][0]["archive_sha256"], zip_sha)
            self.assertEqual(updated_doc["assets"][0]["file_sha256"], exe_sha)

            # 4. Subsequent --check sees only the newer pending tag -> exit 3; without pending -> exit 0
            try:
                sys.stdout = io.StringIO()
                rc_after_pending = sw.main(["--check", "--apps-dir", str(apps_dir)], client=ready_client)
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc_after_pending, 3)

            settled_client = FakeGitHubClient(
                tags_by_prefix={"n4": ["n4-v0.6.20261119", tag]},
                releases_by_tag={tag: ready_release},
                texts_by_url={},
                blobs_by_url={},
            )
            try:
                sys.stdout = io.StringIO()
                rc_after = sw.main(["--check", "--apps-dir", str(apps_dir)], client=settled_client)
            finally:
                sys.stdout = old_stdout
            self.assertEqual(rc_after, 0)

    def test_toml_exact_equal_distinguishes_bool_and_int(self) -> None:
        self.assertFalse(sw.toml_exact_equal({"flag": True}, {"flag": 1}))
        self.assertFalse(sw.toml_exact_equal({"n": 1}, {"n": 1.0}))
        self.assertTrue(sw.toml_exact_equal({"flag": True, "n": [1]}, {"flag": True, "n": [1]}))

    def test_inspect_zip_rejects_embedded_nul_in_raw_archive(self) -> None:
        raw = _make_zip_bytes(
            [
                ("top/n4.exe", b"x", None),
                ("top/LICENSE", b"L", None),
                ("top/NOTICE", b"N", None),
                ("top/ok.txtX.exe", b"payload", None),
            ]
        )
        # Patch local + central directory header bytes in-place (equal length) so CPython's
        # ZipInfo truncates `filename` to 'top/ok.txt' while `orig_filename` keeps the NUL.
        patched = raw.replace(b"top/ok.txtX.exe", b"top/ok.txt\x00.exe")
        self.assertNotEqual(raw, patched)
        with tempfile.TemporaryDirectory() as tmp:
            zp = Path(tmp) / "nul.zip"
            zp.write_bytes(patched)
            with zipfile.ZipFile(zp, "r") as zf:
                nul_info = [i for i in zf.infolist() if i.orig_filename.endswith(".exe") and "ok.txt" in i.orig_filename][0]
                self.assertEqual(nul_info.filename, "top/ok.txt")
                self.assertIn("\x00", nul_info.orig_filename)
            with self.assertRaisesRegex(sw.SyncError, "Embedded NUL"):
                sw.inspect_zip_and_hash_executable(zp, "n4", "n4/n4.exe", "single-top-dir")

    def test_zip_eof_error_reports_per_app_error_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            apps_dir = Path(tmp) / "apps"
            n4_dir = apps_dir / "n4"
            n4_dir.mkdir(parents=True)
            shutil.copy2(REPO_ROOT / "apps" / "n4" / "app.toml", n4_dir / "app.toml")

            zip_bytes = _make_zip_bytes(
                [
                    ("n4-0.7.20261201-windows-x64/n4.exe", b"MZ-exe", None),
                    ("n4-0.7.20261201-windows-x64/LICENSE", b"Apache-2.0", None),
                    ("n4-0.7.20261201-windows-x64/NOTICE", b"Notice", None),
                ]
            )
            zip_sha = hashlib.sha256(zip_bytes).hexdigest()
            zip_name = "n4-0.7.20261201-windows-x64.zip"
            tag = "n4-v0.7.20261201"
            base = f"https://github.com/neurodesk/webapps/releases/download/{tag}"

            release = {
                "draft": False,
                "prerelease": False,
                "assets": [
                    {
                        "name": zip_name,
                        "digest": f"sha256:{zip_sha}",
                        "browser_download_url": f"{base}/{zip_name}",
                    },
                    {
                        "name": f"{zip_name}.sha256",
                        "browser_download_url": f"{base}/{zip_name}.sha256",
                    },
                    {
                        "name": f"{zip_name}.validation.txt",
                        "browser_download_url": f"{base}/{zip_name}.validation.txt",
                    },
                ],
            }
            client = FakeGitHubClient(
                tags_by_prefix={"n4": ["n4-v0.6.20261119", tag]},
                releases_by_tag={tag: release},
                texts_by_url={
                    f"{base}/{zip_name}.sha256": f"{zip_sha}  {zip_name}\n",
                    f"{base}/{zip_name}.validation.txt": f"PASS windows-x64\narchive_sha256={zip_sha}\n",
                },
                blobs_by_url={f"{base}/{zip_name}": zip_bytes},
            )

            orig_open = zipfile.ZipFile.open

            def _raise_eof(self_zf: zipfile.ZipFile, *args: object, **kwargs: object) -> object:
                raise EOFError("simulated premature EOF")

            buf = io.StringIO()
            old_stdout = sys.stdout
            try:
                zipfile.ZipFile.open = _raise_eof  # type: ignore[method-assign]
                sys.stdout = buf
                rc = sw.main(["--apply", "--apps-dir", str(apps_dir), "--json"], client=client)
            finally:
                zipfile.ZipFile.open = orig_open  # type: ignore[method-assign]
                sys.stdout = old_stdout

            self.assertEqual(rc, 1)
            report = json.loads(buf.getvalue())
            self.assertEqual(report["results"][0]["status"], "error")
            self.assertIn("premature EOF", report["results"][0]["detail"])


if __name__ == "__main__":
    unittest.main()
