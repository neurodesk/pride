#!/usr/bin/env python3
"""Check and synchronize pinned neurodesk/webapps release coordinates in apps/*/app.toml.

Uses only the Python 3.11+ standard library. Never sends GitHub API tokens to
release download hosts or across cross-host redirects, cross-checks every
archive SHA-256 three ways (computed digest, .sha256 sidecar, GitHub API
digest) plus the upstream .validation.txt report, inspects ZIP members without
extracting, and performs surgical verified edits to apps/<app>/app.toml.

Exit codes:
  0  All targeted apps are up to date (or all ready updates were applied cleanly).
  1  Validation, network, security, or I/O error.
  2  In --check mode: one or more apps have verified updates available.
  3  No errors (and in --check mode no ready updates), but at least one app has a
     newer upstream tag whose windows-x64.zip release assets are still pending.
"""

from __future__ import annotations

import argparse
import copy
import dataclasses
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import tomllib
from typing import Any
import urllib.error
import urllib.parse
import urllib.request
import zipfile
import zlib


DEFAULT_REPO = "neurodesk/webapps"
API_HOST = "api.github.com"
ALLOWED_DOWNLOAD_HOSTS = frozenset(
    {
        "github.com",
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com",
        "raw.githubusercontent.com",
    }
)
MAX_REDIRECTS = 5
MAX_DOWNLOAD_BYTES = 2 * 1024 * 1024 * 1024  # 2 GiB cap per archive
MAX_TOTAL_UNCOMPRESSED_BYTES = 4 * 1024 * 1024 * 1024  # 4 GiB aggregate expanded cap
MAX_SIDECAR_BYTES = 2 * 1024 * 1024  # 2 MiB cap for .sha256 / .validation.txt
MAX_NOTICE_BYTES = 16 * 1024 * 1024  # 16 MiB cap when reading notice files
MAX_EXE_BYTES = 512 * 1024 * 1024  # 512 MiB cap when hashing executable member
MAX_ZIP_ENTRIES = 20_000
CHUNK_SIZE = 1024 * 1024
USER_AGENT = "neurodesk-pride-sync/1.0"
WINDOWS_INVALID_CHARS = frozenset('<>:"/\\|?*')
WINDOWS_RESERVED_STEMS = frozenset(
    {
        "CON",
        "PRN",
        "AUX",
        "NUL",
        *(f"COM{i}" for i in range(1, 10)),
        "COM\u00b9",
        "COM\u00b2",
        "COM\u00b3",
        *(f"LPT{i}" for i in range(1, 10)),
        "LPT\u00b9",
        "LPT\u00b2",
        "LPT\u00b3",
    }
)

DEFAULT_REQUIRED_NOTICES: tuple[str, ...] = ("LICENSE", "NOTICE")

HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")
SOURCE_URL_RE = re.compile(
    r"^https://github\.com/(?P<repo>[A-Za-z0-9._-]+/[A-Za-z0-9._-]+)/releases/download/"
    r"(?P<tag>(?P<tag_prefix>[A-Za-z0-9-]+)-v(?P<major>\d+)\.(?P<minor>\d+)\.(?P<patch>\d+))/"
    r"(?P<asset>[A-Za-z0-9._-]+-windows-x64\.zip)$"
)
LINK_NEXT_RE = re.compile(r'<([^>]+)>;\s*rel="next"')
WINDOWS_DRIVE_RE = re.compile(r"^[A-Za-z]:")


class SyncError(RuntimeError):
    """Fail-closed error raised during upstream discovery, verification, or rewrite."""


@dataclasses.dataclass(frozen=True)
class TrackedApp:
    """Parsed tracking metadata for a single neurodesk/webapps-backed PRIDE app."""

    app_id: str
    manifest_path: Path
    cli_asset_id: str
    cli_relative_path: str
    archive_layout: str
    repo: str
    tag_prefix: str
    asset_prefix: str
    current_tag: str
    current_version: tuple[int, int, int]
    current_source_url: str
    current_archive_sha256: str
    current_file_sha256: str
    required_notices: tuple[str, ...] = DEFAULT_REQUIRED_NOTICES


@dataclasses.dataclass
class AppSyncResult:
    """Outcome of checking or applying an upstream update for one app."""

    app_id: str
    manifest_path: str
    status: str  # up_to_date | update_available | updated | pending | error
    current_tag: str
    latest_tag: str | None = None
    source_url: str | None = None
    archive_sha256: str | None = None
    file_sha256: str | None = None
    detail: str | None = None


class _RestrictedRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Allow HTTPS redirects only to allow-listed hosts and strip Authorization on host change."""

    max_redirections = MAX_REDIRECTS

    def __init__(self, allowed_hosts: frozenset[str], strip_auth: bool = True) -> None:
        super().__init__()
        self._allowed_hosts = allowed_hosts
        self._strip_auth = strip_auth

    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> urllib.request.Request:
        resolved_url = urllib.parse.urljoin(req.full_url, newurl)
        parsed = urllib.parse.urlsplit(resolved_url)
        host = (parsed.hostname or "").lower()
        if parsed.scheme != "https" or host not in self._allowed_hosts:
            raise SyncError(
                f"Refused redirect to disallowed URL '{resolved_url}' (scheme={parsed.scheme!r}, host={host!r})"
            )
        redirected = super().redirect_request(req, fp, code, msg, headers, resolved_url)
        if redirected is None:
            raise SyncError(f"Redirect handler declined redirect to '{resolved_url}'")
        orig_host = (urllib.parse.urlsplit(req.full_url).hostname or "").lower()
        if self._strip_auth or host != orig_host:
            redirected.headers.pop("Authorization", None)
            redirected.unredirected_hdrs.pop("Authorization", None)
        return redirected


class GitHubClient:
    """HTTP client isolating authenticated GitHub API calls from unauthenticated asset downloads."""

    def __init__(self, token: str | None = None, timeout: int = 60) -> None:
        self._token = token.strip() if token else None
        self._timeout = timeout
        self._api_opener = urllib.request.build_opener(
            _RestrictedRedirectHandler(frozenset({API_HOST}), strip_auth=False)
        )
        self._download_opener = urllib.request.build_opener(
            _RestrictedRedirectHandler(ALLOWED_DOWNLOAD_HOSTS, strip_auth=True)
        )

    def _validate_url(self, url: str, allowed_hosts: frozenset[str]) -> None:
        parsed = urllib.parse.urlsplit(url)
        host = (parsed.hostname or "").lower()
        if parsed.scheme != "https" or host not in allowed_hosts:
            raise SyncError(
                f"Refused request to disallowed URL '{url}' (scheme={parsed.scheme!r}, host={host!r})"
            )

    def get_api_json(self, url: str, allow_404: bool = False) -> tuple[Any, dict[str, str]]:
        """Perform an authenticated GET against api.github.com and parse JSON + headers."""
        self._validate_url(url, frozenset({API_HOST}))
        headers = {
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": USER_AGENT,
        }
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"
        req = urllib.request.Request(url, headers=headers, method="GET")
        try:
            with self._api_opener.open(req, timeout=self._timeout) as resp:
                raw = resp.read(16 * 1024 * 1024)
                resp_headers = {k.lower(): v for k, v in resp.headers.items()}
                return json.loads(raw.decode("utf-8")), resp_headers
        except urllib.error.HTTPError as exc:
            if allow_404 and exc.code == 404:
                return None, {}
            raise SyncError(f"GitHub API request failed ({exc.code}) for {url}: {exc.reason}") from exc
        except (urllib.error.URLError, TimeoutError, json.JSONDecodeError) as exc:
            raise SyncError(f"GitHub API request failed for {url}: {exc}") from exc

    def list_matching_tags(self, repo: str, tag_prefix: str) -> list[str]:
        """List all git tag names under `refs/tags/<tag_prefix>-v*` with pagination."""
        quoted_prefix = urllib.parse.quote(f"{tag_prefix}-v", safe="")
        url: str | None = f"https://{API_HOST}/repos/{repo}/git/matching-refs/tags/{quoted_prefix}?per_page=100"
        tags: list[str] = []
        pages = 0
        while url is not None:
            pages += 1
            if pages > 50:
                raise SyncError(f"Exceeded pagination limit while listing tags for {repo} ({tag_prefix})")
            data, headers = self.get_api_json(url, allow_404=False)
            if not isinstance(data, list):
                raise SyncError(f"Unexpected non-list response from {url}")
            for entry in data:
                ref = entry.get("ref") if isinstance(entry, dict) else None
                if isinstance(ref, str) and ref.startswith("refs/tags/"):
                    tags.append(ref[len("refs/tags/") :])
            link = headers.get("link", "")
            m = LINK_NEXT_RE.search(link)
            url = m.group(1) if m else None
        return tags

    def get_release_by_tag(self, repo: str, tag: str) -> dict[str, Any] | None:
        """Fetch a GitHub release object by exact tag name, or None if not yet published."""
        quoted_tag = urllib.parse.quote(tag, safe="")
        url = f"https://{API_HOST}/repos/{repo}/releases/tags/{quoted_tag}"
        data, _ = self.get_api_json(url, allow_404=True)
        if data is None:
            return None
        if not isinstance(data, dict):
            raise SyncError(f"Unexpected release response type for {tag}")
        return data

    def download_text(self, url: str, max_bytes: int = MAX_SIDECAR_BYTES) -> str:
        """Download a small UTF-8 sidecar file unauthenticated with strict host allow-listing."""
        self._validate_url(url, ALLOWED_DOWNLOAD_HOSTS)
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT}, method="GET")
        try:
            with self._download_opener.open(req, timeout=self._timeout) as resp:
                buf = bytearray()
                while True:
                    chunk = resp.read(65536)
                    if not chunk:
                        break
                    buf.extend(chunk)
                    if len(buf) > max_bytes:
                        raise SyncError(f"Sidecar download exceeded {max_bytes} byte limit: {url}")
                return buf.decode("utf-8")
        except (urllib.error.HTTPError, urllib.error.URLError, TimeoutError, UnicodeDecodeError) as exc:
            raise SyncError(f"Failed to download sidecar {url}: {exc}") from exc

    def download_to_file(self, url: str, dest: Path, max_bytes: int = MAX_DOWNLOAD_BYTES) -> str:
        """Stream an archive to `dest` unauthenticated, returning lowercase hex SHA-256."""
        self._validate_url(url, ALLOWED_DOWNLOAD_HOSTS)
        req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT}, method="GET")
        hasher = hashlib.sha256()
        total = 0
        try:
            with self._download_opener.open(req, timeout=self._timeout) as resp, dest.open("wb") as out:
                while True:
                    chunk = resp.read(CHUNK_SIZE)
                    if not chunk:
                        break
                    total += len(chunk)
                    if total > max_bytes:
                        raise SyncError(f"Archive download exceeded {max_bytes} byte limit: {url}")
                    hasher.update(chunk)
                    out.write(chunk)
        except SyncError:
            raise
        except (urllib.error.HTTPError, urllib.error.URLError, TimeoutError, OSError) as exc:
            raise SyncError(f"Failed to download archive {url}: {exc}") from exc
        return hasher.hexdigest().lower()


def parse_version_from_tag(tag: str, tag_prefix: str) -> tuple[int, int, int] | None:
    """Parse `<tag_prefix>-v<major>.<minor>.<patch>` strictly into a 3-int tuple."""
    pattern = rf"^{re.escape(tag_prefix)}-v(\d+)\.(\d+)\.(\d+)$"
    m = re.match(pattern, tag)
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def select_candidate_tags(
    tags: list[str], tag_prefix: str, current_version: tuple[int, int, int]
) -> list[tuple[str, tuple[int, int, int]]]:
    """Return all tags strictly newer than `current_version`, sorted newest-first."""
    by_ver: dict[tuple[int, int, int], str] = {}
    for tag in tags:
        ver = parse_version_from_tag(tag, tag_prefix)
        if ver is None or ver <= current_version:
            continue
        by_ver[ver] = tag
    return [(by_ver[v], v) for v in sorted(by_ver.keys(), reverse=True)]


def select_latest_tag(
    tags: list[str], tag_prefix: str, current_version: tuple[int, int, int]
) -> tuple[str, tuple[int, int, int]] | None:
    """Return the highest-versioned tag strictly newer than `current_version`, or None."""
    candidates = select_candidate_tags(tags, tag_prefix, current_version)
    return candidates[0] if candidates else None


def discover_tracked_apps(
    apps_dir: Path, target_repo: str = DEFAULT_REPO, only_apps: set[str] | None = None
) -> list[TrackedApp]:
    """Scan `apps/*/app.toml` for declarative webapp manifests pinned to `target_repo`."""
    if not apps_dir.is_dir():
        raise SyncError(f"Apps directory not found: {apps_dir}")
    tracked: list[TrackedApp] = []
    for manifest_path in sorted(apps_dir.glob("*/app.toml")):
        try:
            doc = tomllib.loads(manifest_path.read_text(encoding="utf-8"))
        except (OSError, tomllib.TOMLDecodeError) as exc:
            raise SyncError(f"Failed to read/parse {manifest_path}: {exc}") from exc
        app_id = doc.get("id")
        if not isinstance(app_id, str):
            continue
        if only_apps is not None and app_id not in only_apps:
            continue
        webapp = doc.get("webapp")
        if not isinstance(webapp, dict):
            continue
        cli_asset_id = webapp.get("cli_asset_id")
        if not isinstance(cli_asset_id, str):
            continue
        archive_layout = webapp.get("archive_layout", "single-top-dir")
        if archive_layout not in ("single-top-dir", "flat"):
            raise SyncError(f"{manifest_path}: unsupported webapp.archive_layout={archive_layout!r}")
        assets = doc.get("assets", [])
        cli_assets = [a for a in assets if isinstance(a, dict) and a.get("id") == cli_asset_id]
        if len(cli_assets) != 1:
            raise SyncError(f"{manifest_path}: expected 1 asset with id={cli_asset_id!r}, found {len(cli_assets)}")
        cli_asset = cli_assets[0]
        source_url = cli_asset.get("source_url")
        if not isinstance(source_url, str):
            continue
        m = SOURCE_URL_RE.match(source_url)
        if not m or m.group("repo").lower() != target_repo.lower():
            continue

        version = (int(m.group("major")), int(m.group("minor")), int(m.group("patch")))
        ver_str = f"{version[0]}.{version[1]}.{version[2]}"
        asset_name = m.group("asset")
        suffix = f"-{ver_str}-windows-x64.zip"
        if not asset_name.endswith(suffix) or len(asset_name) <= len(suffix):
            raise SyncError(
                f"{manifest_path}: asset filename '{asset_name}' does not end with '{suffix}'"
            )
        asset_prefix = asset_name[: -len(suffix)]
        rel_path = cli_asset.get("relative_path")
        archive_sha = cli_asset.get("archive_sha256")
        file_sha = cli_asset.get("file_sha256")
        if not isinstance(rel_path, str) or not isinstance(archive_sha, str) or not isinstance(file_sha, str):
            raise SyncError(f"{manifest_path}: CLI asset '{cli_asset_id}' missing required path or hash fields")

        rel_subdir = rel_path.split("/", 1)[0] if "/" in rel_path else ""
        packaging = doc.get("packaging")
        archive_notices: list[str] = []
        if isinstance(packaging, dict) and isinstance(packaging.get("required_notices"), list):
            prefix = f"{rel_subdir}/" if rel_subdir else ""
            for entry in packaging["required_notices"]:
                if isinstance(entry, str) and prefix and entry.startswith(prefix):
                    archive_notices.append(entry[len(prefix) :])
        resolved_notices = tuple(archive_notices) if archive_notices else DEFAULT_REQUIRED_NOTICES

        tracked.append(
            TrackedApp(
                app_id=app_id,
                manifest_path=manifest_path,
                cli_asset_id=cli_asset_id,
                cli_relative_path=rel_path,
                archive_layout=archive_layout,
                repo=m.group("repo"),
                tag_prefix=m.group("tag_prefix"),
                asset_prefix=asset_prefix,
                current_tag=m.group("tag"),
                current_version=version,
                current_source_url=source_url,
                current_archive_sha256=archive_sha.lower(),
                current_file_sha256=file_sha.lower(),
                required_notices=resolved_notices,
            )
        )

    if only_apps is not None:
        found = {a.app_id for a in tracked}
        missing = sorted(only_apps - found)
        if missing:
            raise SyncError(
                f"Requested --app id(s) not tracked under {target_repo}: {', '.join(missing)}"
            )
    return tracked


def parse_sha256_sidecar(text: str, expected_filename: str) -> str:
    """Parse a `<64-hex>  <filename>` sidecar matching `expected_filename` exactly."""
    lines = [ln.strip() for ln in text.splitlines() if ln.strip()]
    if len(lines) != 1:
        raise SyncError(f"Expected single non-empty line in .sha256 sidecar, got {len(lines)}")
    m = re.match(r"^([0-9a-fA-F]{64})\s+\*?([^\s]+)$", lines[0])
    if not m:
        raise SyncError(f"Malformed .sha256 sidecar line: {lines[0]!r}")
    digest = m.group(1).lower()
    fname = m.group(2)
    if fname != expected_filename:
        raise SyncError(
            f".sha256 sidecar filename mismatch: expected {expected_filename!r}, got {fname!r}"
        )
    return digest


def verify_validation_report(text: str, expected_filename: str, expected_sha256: str) -> None:
    """Verify upstream Windows `.validation.txt` report (supports Node/TS and Rust formats)."""
    lines = [ln.strip() for ln in text.splitlines() if ln.strip()]
    if not lines:
        raise SyncError(f"Validation report for {expected_filename} is empty")
    expected_lower = expected_sha256.lower()

    # Format A (Node/TS webapps): line 1 = 'PASS windows-x64', required 'archive_sha256=<hex>'
    if lines[0] == "PASS windows-x64":
        sha_lines = [ln for ln in lines if ln.startswith("archive_sha256=")]
        if not sha_lines:
            raise SyncError(f"Validation report for {expected_filename} missing archive_sha256= line")
        reported_vals = {ln.split("=", 1)[1].strip().lower() for ln in sha_lines}
        if len(reported_vals) != 1 or next(iter(reported_vals)) != expected_lower:
            raise SyncError(
                f"Validation report archive_sha256 mismatch or conflict for {expected_filename}: "
                f"expected {expected_lower}, got {sorted(reported_vals)}"
            )
        return

    # Format B (Rust synthsr): 'archive: <name>', 'sha256: <hex>', 'extracted package: ok',
    # 'packaged CPU inference: ok'
    if lines[0] == f"archive: {expected_filename}":
        sha_lines = [ln for ln in lines if ln.startswith("sha256:")]
        if not sha_lines:
            raise SyncError(f"Validation report for {expected_filename} missing 'sha256:' line")
        reported_vals = {ln.split(":", 1)[1].strip().lower() for ln in sha_lines}
        if len(reported_vals) != 1 or next(iter(reported_vals)) != expected_lower:
            raise SyncError(
                f"Validation report sha256 mismatch or conflict for {expected_filename}: "
                f"expected {expected_lower}, got {sorted(reported_vals)}"
            )
        if "extracted package: ok" not in lines or "packaged CPU inference: ok" not in lines:
            raise SyncError(
                f"Validation report for {expected_filename} did not record passing extraction and CPU inference"
            )
        return

    raise SyncError(
        f"Unrecognized or failing validation report for {expected_filename}: first line {lines[0]!r}"
    )


def inspect_zip_and_hash_executable(
    zip_path: Path,
    app_id: str,
    cli_relative_path: str,
    archive_layout: str,
    required_notices: tuple[str, ...] | None = None,
) -> str:
    """Safely inspect a Windows ZIP without extracting, verify notices, and hash its entry EXE."""
    rel_parts = cli_relative_path.split("/")
    if len(rel_parts) != 2 or not rel_parts[0] or not rel_parts[1]:
        raise SyncError(
            f"Expected CLI asset relative_path '<subdir>/<exe>' for {app_id}, got {cli_relative_path!r}"
        )
    expected_exe = rel_parts[1]
    notices = required_notices if required_notices is not None else DEFAULT_REQUIRED_NOTICES

    try:
        zf = zipfile.ZipFile(zip_path, "r")
    except (zipfile.BadZipFile, OSError) as exc:
        raise SyncError(f"Downloaded archive {zip_path.name} is not a valid ZIP: {exc}") from exc

    try:
        with zf:
            infos = zf.infolist()
            if not infos:
                raise SyncError(f"Archive {zip_path.name} is empty")
            if len(infos) > MAX_ZIP_ENTRIES:
                raise SyncError(
                    f"Archive {zip_path.name} has {len(infos)} entries, exceeding cap {MAX_ZIP_ENTRIES}"
                )

            seen_files_lower: set[str] = set()
            seen_dirs_lower: set[str] = set()
            file_entries: list[tuple[list[str], zipfile.ZipInfo]] = []
            top_components: set[str] = set()
            total_uncompressed = 0

            for info in infos:
                raw_name = info.filename
                orig_name = getattr(info, "orig_filename", raw_name)
                if orig_name != raw_name or "\x00" in orig_name:
                    raise SyncError(
                        f"Embedded NUL byte refused in ZIP member name in {zip_path.name}: {orig_name!r}"
                    )
                if not raw_name or "\\" in raw_name or "\x00" in raw_name:
                    raise SyncError(f"Unsafe ZIP member name in {zip_path.name}: {raw_name!r}")
                if raw_name.startswith("/") or WINDOWS_DRIVE_RE.match(raw_name):
                    raise SyncError(f"Absolute or drive-prefixed ZIP member in {zip_path.name}: {raw_name!r}")

                mode = info.external_attr >> 16
                if stat.S_ISLNK(mode):
                    raise SyncError(f"Symbolic link refused in ZIP archive {zip_path.name}: {raw_name!r}")

                if info.file_size < 0:
                    raise SyncError(f"Negative member size in ZIP archive {zip_path.name}: {raw_name!r}")
                total_uncompressed += info.file_size
                if total_uncompressed > MAX_TOTAL_UNCOMPRESSED_BYTES:
                    raise SyncError(
                        f"Aggregate uncompressed size in {zip_path.name} exceeds cap "
                        f"{MAX_TOTAL_UNCOMPRESSED_BYTES} bytes"
                    )

                is_dir = info.is_dir() or raw_name.endswith("/")
                stripped = raw_name.rstrip("/")
                if not stripped:
                    raise SyncError(f"Empty path in ZIP archive {zip_path.name}: {raw_name!r}")
                parts = stripped.split("/")
                for seg in parts:
                    if (
                        not seg
                        or seg in (".", "..")
                        or seg.endswith(".")
                        or seg.endswith(" ")
                        or any(ch in WINDOWS_INVALID_CHARS or ord(ch) < 32 for ch in seg)
                    ):
                        raise SyncError(
                            f"Unsafe or Windows-invalid path segment in ZIP archive {zip_path.name}: {raw_name!r}"
                        )
                    stem = seg.split(".", 1)[0].upper()
                    if stem in WINDOWS_RESERVED_STEMS:
                        raise SyncError(
                            f"Windows reserved device name in ZIP archive {zip_path.name}: {raw_name!r}"
                        )

                top_components.add(parts[0])
                for depth in range(1, len(parts)):
                    seen_dirs_lower.add("/".join(parts[:depth]).lower())
                if is_dir:
                    seen_dirs_lower.add("/".join(parts).lower())
                    continue

                lower_key = "/".join(parts).lower()
                if lower_key in seen_files_lower:
                    raise SyncError(
                        f"Duplicate or Windows case-colliding member in {zip_path.name}: {raw_name!r}"
                    )
                seen_files_lower.add(lower_key)
                file_entries.append((parts, info))

            file_dir_collisions = seen_files_lower & seen_dirs_lower
            if file_dir_collisions:
                sample = sorted(file_dir_collisions)[0]
                raise SyncError(
                    f"Windows case-colliding file/directory conflict in {zip_path.name}: {sample!r}"
                )

            if not file_entries:
                raise SyncError(f"Archive {zip_path.name} contains no regular files")

            mapped_files: dict[str, zipfile.ZipInfo] = {}
            if archive_layout == "single-top-dir":
                if len(top_components) != 1:
                    raise SyncError(
                        f"Expected single top-level directory for {app_id} (layout=single-top-dir), "
                        f"found {sorted(top_components)}"
                    )
                for parts, info in file_entries:
                    if len(parts) < 2:
                        raise SyncError(
                            f"Stray top-level file {info.filename!r} in single-top-dir archive for {app_id}"
                        )
                    rel = "/".join(parts[1:])
                    mapped_files[rel] = info
            elif archive_layout == "flat":
                for parts, info in file_entries:
                    rel = "/".join(parts)
                    mapped_files[rel] = info
            else:
                raise SyncError(f"Unsupported archive_layout {archive_layout!r} for {app_id}")

            # Exact-path executable lookup + case-insensitive ambiguity rejection.
            exe_matches = [
                info for rel, info in mapped_files.items() if rel.lower() == expected_exe.lower()
            ]
            if len(exe_matches) != 1:
                raise SyncError(
                    f"Expected exactly one mapped executable '{expected_exe}' for {app_id} "
                    f"(layout={archive_layout}); found {len(exe_matches)}"
                )
            exe_info = exe_matches[0]
            if exe_info.file_size <= 0:
                raise SyncError(f"Mapped executable '{expected_exe}' in {zip_path.name} is empty")
            if exe_info.file_size > MAX_EXE_BYTES:
                raise SyncError(
                    f"Mapped executable '{expected_exe}' size ({exe_info.file_size}) exceeds cap {MAX_EXE_BYTES}"
                )

            # Verify required upstream license/notice files exist, decompress cleanly, and are non-empty.
            mapped_lower = {rel.lower(): info for rel, info in mapped_files.items()}
            for notice in notices:
                notice_info = mapped_lower.get(notice.lower())
                if notice_info is None or notice_info.file_size <= 0:
                    raise SyncError(
                        f"Required upstream license/notice file missing or empty in {zip_path.name} "
                        f"for {app_id}: {notice}"
                    )
                if notice_info.file_size > MAX_NOTICE_BYTES:
                    raise SyncError(
                        f"Required notice file '{notice}' in {zip_path.name} exceeds cap {MAX_NOTICE_BYTES}"
                    )
                notice_read = 0
                with zf.open(notice_info, "r") as nfh:
                    while True:
                        nchunk = nfh.read(65536)
                        if not nchunk:
                            break
                        notice_read += len(nchunk)
                        if notice_read > MAX_NOTICE_BYTES:
                            raise SyncError(
                                f"Decompressed notice file '{notice}' in {zip_path.name} exceeded cap {MAX_NOTICE_BYTES}"
                            )
                if notice_read == 0:
                    raise SyncError(
                        f"Required upstream license/notice file decoded to 0 bytes in {zip_path.name} "
                        f"for {app_id}: {notice}"
                    )

            # Stream the executable member to compute file_sha256 without extracting to disk.
            hasher = hashlib.sha256()
            read_bytes = 0
            with zf.open(exe_info, "r") as fh:
                while True:
                    chunk = fh.read(CHUNK_SIZE)
                    if not chunk:
                        break
                    read_bytes += len(chunk)
                    if read_bytes > MAX_EXE_BYTES:
                        raise SyncError(
                            f"Decompressed executable '{expected_exe}' exceeded cap {MAX_EXE_BYTES}"
                        )
                    hasher.update(chunk)
            if read_bytes == 0:
                raise SyncError(f"Mapped executable '{expected_exe}' in {zip_path.name} decoded to 0 bytes")
            return hasher.hexdigest().lower()
    except SyncError:
        raise
    except (zipfile.BadZipFile, zlib.error, EOFError, NotImplementedError, OSError) as exc:
        raise SyncError(f"ZIP inspection failed for {zip_path.name}: {exc}") from exc


def toml_exact_equal(a: Any, b: Any) -> bool:
    """Type-aware recursive equality check so e.g. bool True != int 1."""
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(toml_exact_equal(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(toml_exact_equal(x, y) for x, y in zip(a, b))
    return bool(a == b)


def rewrite_manifest_asset_pins(
    original_text: str,
    cli_asset_id: str,
    new_source_url: str,
    new_archive_sha256: str,
    new_file_sha256: str,
) -> str:
    """Surgically update only `source_url`, `archive_sha256`, and `file_sha256` in one `[[assets]]` block."""
    if not HEX64_RE.match(new_archive_sha256) or not HEX64_RE.match(new_file_sha256):
        raise SyncError("Refusing to write non-64-hex SHA-256 into app.toml")
    if '"' in new_source_url or "\n" in new_source_url or "\r" in new_source_url:
        raise SyncError(f"Refusing to write unsafe source_url into app.toml: {new_source_url!r}")

    before_doc = tomllib.loads(original_text)
    lines = original_text.splitlines(keepends=True)

    # Identify all [[assets]] section index ranges [start, end).
    asset_ranges: list[tuple[int, int]] = []
    idx = 0
    while idx < len(lines):
        stripped = lines[idx].strip()
        if stripped == "[[assets]]":
            start = idx
            idx += 1
            while idx < len(lines):
                nxt = lines[idx].strip()
                if nxt.startswith("["):
                    break
                idx += 1
            asset_ranges.append((start, idx))
        else:
            idx += 1

    id_re = re.compile(rf'^\s*id\s*=\s*"{re.escape(cli_asset_id)}"\s*(#.*)?$')
    matched_ranges = [
        (s, e) for s, e in asset_ranges if any(id_re.match(lines[i].rstrip("\r\n")) for i in range(s + 1, e))
    ]
    if len(matched_ranges) != 1:
        raise SyncError(
            f"Expected exactly 1 [[assets]] block for id={cli_asset_id!r}; found {len(matched_ranges)}"
        )
    block_start, block_end = matched_ranges[0]

    replacements = {
        "source_url": new_source_url,
        "archive_sha256": new_archive_sha256.lower(),
        "file_sha256": new_file_sha256.lower(),
    }
    updated_lines = list(lines)

    for key, new_val in replacements.items():
        key_re = re.compile(rf'^(\s*{re.escape(key)}\s*=\s*)"([^"\r\n]*)"(\s*(?:#.*)?)$')
        matching_indices = []
        for i in range(block_start + 1, block_end):
            line_no_eol = updated_lines[i].rstrip("\r\n")
            if re.match(rf"^\s*{re.escape(key)}\s*=", line_no_eol):
                matching_indices.append(i)
        if len(matching_indices) != 1:
            raise SyncError(
                f"Expected exactly 1 '{key}' line in [[assets]] id={cli_asset_id!r}; found {len(matching_indices)}"
            )
        line_idx = matching_indices[0]
        raw_line = updated_lines[line_idx]
        eol = "\r\n" if raw_line.endswith("\r\n") else ("\n" if raw_line.endswith("\n") else "")
        body = raw_line[: len(raw_line) - len(eol)] if eol else raw_line
        m = key_re.match(body)
        if not m:
            raise SyncError(f"Unsupported '{key}' assignment format in app.toml: {body!r}")
        updated_lines[line_idx] = f'{m.group(1)}"{new_val}"{m.group(3)}{eol}'

    updated_text = "".join(updated_lines)
    after_doc = tomllib.loads(updated_text)

    # Verify with tomllib that ONLY the 3 target keys in the 1 target asset changed.
    expected_doc = copy.deepcopy(before_doc)
    target_assets = [a for a in expected_doc.get("assets", []) if a.get("id") == cli_asset_id]
    if len(target_assets) != 1:
        raise SyncError(f"Internal error: expected 1 asset {cli_asset_id!r} in parsed TOML")
    target_assets[0]["source_url"] = new_source_url
    target_assets[0]["archive_sha256"] = new_archive_sha256.lower()
    target_assets[0]["file_sha256"] = new_file_sha256.lower()
    if not toml_exact_equal(after_doc, expected_doc):
        raise SyncError(f"Surgical TOML edit changed unexpected fields or types for {cli_asset_id!r}")

    return updated_text


def apply_manifest_update(
    manifest_path: Path,
    cli_asset_id: str,
    new_source_url: str,
    new_archive_sha256: str,
    new_file_sha256: str,
    runner_exe: Path | None = None,
) -> None:
    """Rewrite `manifest_path` atomically, optionally validating with `pride-runner` first."""
    original_text = manifest_path.read_text(encoding="utf-8")
    updated_text = rewrite_manifest_asset_pins(
        original_text=original_text,
        cli_asset_id=cli_asset_id,
        new_source_url=new_source_url,
        new_archive_sha256=new_archive_sha256,
        new_file_sha256=new_file_sha256,
    )
    fd, tmp_name = tempfile.mkstemp(prefix=".app.toml.", suffix=".tmp", dir=str(manifest_path.parent))
    tmp_path = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as handle:
            handle.write(updated_text)
        if runner_exe is not None:
            proc = subprocess.run(
                [str(runner_exe), "validate-manifest", "--manifest", str(tmp_path)],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode != 0:
                raise SyncError(
                    f"pride-runner validate-manifest rejected updated {manifest_path}: "
                    f"{proc.stderr.strip() or proc.stdout.strip()}"
                )
        os.replace(tmp_path, manifest_path)
    finally:
        if tmp_path.exists():
            tmp_path.unlink()


def sync_one_app(
    app: TrackedApp,
    client: GitHubClient,
    apply_changes: bool,
    runner_exe: Path | None = None,
) -> AppSyncResult:
    """Check (and optionally apply) the latest verified upstream release for one tracked app."""
    tags = client.list_matching_tags(app.repo, app.tag_prefix)
    candidates = select_candidate_tags(tags, app.tag_prefix, app.current_version)
    if not candidates:
        return AppSyncResult(
            app_id=app.app_id,
            manifest_path=str(app.manifest_path),
            status="up_to_date",
            current_tag=app.current_tag,
            latest_tag=app.current_tag,
        )

    pending_notes: list[tuple[str, str]] = []
    chosen: tuple[str, str, dict[str, Any], dict[str, Any], dict[str, Any]] | None = None

    for cand_tag, cand_ver in candidates:
        ver_str = f"{cand_ver[0]}.{cand_ver[1]}.{cand_ver[2]}"
        release = client.get_release_by_tag(app.repo, cand_tag)
        if release is None:
            pending_notes.append((cand_tag, f"Release for tag {cand_tag} is not published yet"))
            continue
        if release.get("draft") or release.get("prerelease"):
            pending_notes.append((cand_tag, f"Release {cand_tag} is draft or prerelease"))
            continue

        zip_name = f"{app.asset_prefix}-{ver_str}-windows-x64.zip"
        sha_name = f"{zip_name}.sha256"
        val_name = f"{zip_name}.validation.txt"
        assets_by_name = {
            a["name"]: a
            for a in release.get("assets", [])
            if isinstance(a, dict) and isinstance(a.get("name"), str)
        }
        if zip_name not in assets_by_name:
            pending_notes.append(
                (cand_tag, f"Windows asset {zip_name} not yet uploaded to release {cand_tag}")
            )
            continue
        if sha_name not in assets_by_name or val_name not in assets_by_name:
            pending_notes.append(
                (cand_tag, f"Sidecar .sha256 or .validation.txt not yet uploaded for {zip_name}")
            )
            continue

        chosen = (
            cand_tag,
            zip_name,
            assets_by_name[zip_name],
            assets_by_name[sha_name],
            assets_by_name[val_name],
        )
        break

    if chosen is None:
        newest_tag, newest_reason = pending_notes[0]
        return AppSyncResult(
            app_id=app.app_id,
            manifest_path=str(app.manifest_path),
            status="pending",
            current_tag=app.current_tag,
            latest_tag=newest_tag,
            detail=newest_reason,
        )

    latest_tag, zip_name, zip_asset, sha_asset, val_asset = chosen

    canonical_source_url = f"https://github.com/{app.repo}/releases/download/{latest_tag}/{zip_name}"
    zip_download_url = zip_asset.get("browser_download_url")
    sha_download_url = sha_asset.get("browser_download_url")
    val_download_url = val_asset.get("browser_download_url")
    if zip_download_url != canonical_source_url:
        raise SyncError(
            f"Unexpected browser_download_url for {zip_name}: expected {canonical_source_url!r}, "
            f"got {zip_download_url!r}"
        )
    if not isinstance(sha_download_url, str) or not isinstance(val_download_url, str):
        raise SyncError(f"Missing browser_download_url for sidecar assets on {latest_tag}")

    sidecar_sha = parse_sha256_sidecar(client.download_text(sha_download_url), zip_name)

    # Require a well-formed GitHub API SHA-256 digest (fail closed instead of silently dropping to two-way).
    api_digest_raw = zip_asset.get("digest")
    if not isinstance(api_digest_raw, str) or not api_digest_raw.startswith("sha256:"):
        raise SyncError(
            f"Missing or unsupported GitHub API sha256 digest for {zip_name}: {api_digest_raw!r}"
        )
    api_sha = api_digest_raw[len("sha256:") :].lower()
    if not HEX64_RE.match(api_sha):
        raise SyncError(f"Malformed GitHub API digest for {zip_name}: {api_digest_raw!r}")
    if api_sha != sidecar_sha:
        raise SyncError(
            f"Digest mismatch between GitHub API ({api_sha}) and .sha256 sidecar ({sidecar_sha}) for {zip_name}"
        )

    val_text = client.download_text(val_download_url)
    verify_validation_report(val_text, zip_name, sidecar_sha)

    skipped_note = ""
    if pending_notes:
        skipped_tags = ", ".join(t for t, _ in pending_notes)
        skipped_note = f"; newer pending tag(s) skipped: {skipped_tags}"

    if not apply_changes:
        return AppSyncResult(
            app_id=app.app_id,
            manifest_path=str(app.manifest_path),
            status="update_available",
            current_tag=app.current_tag,
            latest_tag=latest_tag,
            source_url=canonical_source_url,
            archive_sha256=sidecar_sha,
            detail=(
                f"Verified release metadata, GitHub API digest, .sha256 sidecar, and .validation.txt "
                f"for {latest_tag} (archive ZIP downloaded and inspected in --apply){skipped_note}"
            ),
        )

    with tempfile.TemporaryDirectory(prefix=f"pride-sync-{app.app_id}-") as tmpdir:
        tmp_zip = Path(tmpdir) / zip_name
        computed_archive_sha = client.download_to_file(zip_download_url, tmp_zip)
        if computed_archive_sha != sidecar_sha:
            raise SyncError(
                f"Downloaded archive SHA-256 mismatch for {zip_name}: "
                f"expected {sidecar_sha}, computed {computed_archive_sha}"
            )
        computed_file_sha = inspect_zip_and_hash_executable(
            zip_path=tmp_zip,
            app_id=app.app_id,
            cli_relative_path=app.cli_relative_path,
            archive_layout=app.archive_layout,
            required_notices=app.required_notices,
        )

    apply_manifest_update(
        manifest_path=app.manifest_path,
        cli_asset_id=app.cli_asset_id,
        new_source_url=canonical_source_url,
        new_archive_sha256=computed_archive_sha,
        new_file_sha256=computed_file_sha,
        runner_exe=runner_exe,
    )
    return AppSyncResult(
        app_id=app.app_id,
        manifest_path=str(app.manifest_path),
        status="updated",
        current_tag=app.current_tag,
        latest_tag=latest_tag,
        source_url=canonical_source_url,
        archive_sha256=computed_archive_sha,
        file_sha256=computed_file_sha,
        detail=f"Updated {app.app_id} from {app.current_tag} to {latest_tag}{skipped_note}",
    )


def determine_exit_code(results: list[AppSyncResult], apply_changes: bool) -> int:
    """Compute CLI exit code from per-app sync results."""
    if any(r.status == "error" for r in results):
        return 1
    if not apply_changes and any(r.status == "update_available" for r in results):
        return 2
    if any(r.status == "pending" for r in results):
        return 3
    return 0


def build_arg_parser() -> argparse.ArgumentParser:
    """Construct the CLI argument parser."""
    parser = argparse.ArgumentParser(
        description="Check and sync pinned neurodesk/webapps release coordinates in apps/*/app.toml."
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--check",
        action="store_true",
        help="Check upstream releases without modifying manifests (default).",
    )
    mode.add_argument(
        "--apply",
        action="store_true",
        help="Download, verify, inspect, and surgically update apps/*/app.toml.",
    )
    parser.add_argument(
        "--app",
        action="append",
        dest="apps",
        help="Limit to one or more specific app IDs (repeatable).",
    )
    parser.add_argument(
        "--apps-dir",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "apps",
        help="Path to the apps/ directory (default: <repo>/apps).",
    )
    parser.add_argument(
        "--repo",
        default=DEFAULT_REPO,
        help=f"Upstream GitHub owner/repo to track (default: {DEFAULT_REPO}).",
    )
    parser.add_argument(
        "--runner",
        type=Path,
        default=None,
        help="Optional pride-runner binary used to run validate-manifest before atomic write.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="as_json",
        help="Emit machine-readable JSON report to stdout.",
    )
    return parser


def main(argv: list[str] | None = None, client: GitHubClient | None = None) -> int:
    """CLI entry point."""
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    apply_changes = bool(args.apply)
    only_apps = set(args.apps) if args.apps else None
    runner_exe = args.runner.resolve() if args.runner is not None else None
    if runner_exe is not None and not runner_exe.is_file():
        print(f"error: --runner binary not found: {runner_exe}", file=sys.stderr)
        return 1

    try:
        tracked = discover_tracked_apps(args.apps_dir, target_repo=args.repo, only_apps=only_apps)
    except SyncError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if client is None:
        token = os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN")
        client = GitHubClient(token=token)

    results: list[AppSyncResult] = []
    for app in tracked:
        try:
            res = sync_one_app(app, client=client, apply_changes=apply_changes, runner_exe=runner_exe)
        except (
            SyncError,
            zipfile.BadZipFile,
            zlib.error,
            EOFError,
            NotImplementedError,
            OSError,
            tomllib.TOMLDecodeError,
        ) as exc:
            res = AppSyncResult(
                app_id=app.app_id,
                manifest_path=str(app.manifest_path),
                status="error",
                current_tag=app.current_tag,
                detail=str(exc),
            )
        results.append(res)

    exit_code = determine_exit_code(results, apply_changes=apply_changes)
    if args.as_json:
        payload = {
            "mode": "apply" if apply_changes else "check",
            "repo": args.repo,
            "exit_code": exit_code,
            "results": [dataclasses.asdict(r) for r in results],
        }
        print(json.dumps(payload, indent=2))
    else:
        for r in results:
            tag_info = f"{r.current_tag} -> {r.latest_tag}" if r.latest_tag and r.latest_tag != r.current_tag else r.current_tag
            suffix = f" ({r.detail})" if r.detail else ""
            print(f"[{r.status:16s}] {r.app_id:18s} {tag_info}{suffix}")
    return exit_code


if __name__ == "__main__":
    sys.exit(main())
