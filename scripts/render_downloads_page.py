#!/usr/bin/env python3
"""Render the downloads page at build time.

The release files are copied into the site before this runs, so the version and one row per
file present can be written into the HTML. The page then needs no script, and a browser that
cached an older script or stylesheet cannot leave it stuck.
"""
import html
import re
import sys
from pathlib import Path

VERSION_PLACEHOLDER = "${IUNA_VERSION}"
ROWS_RE = re.compile(r"(<tbody data-download-rows>)(.*?)(\s*</tbody>)", re.DOTALL)
ROW_INDENT = "\n          "

# Title, description, file name after "iuna-v<version>-", and the button label.
ARTIFACTS = [
    (
        "macOS · Apple silicon",
        "Desktop app with a built-in node",
        "macos-aarch64-desktop.app.zip",
        "app.zip",
    ),
    (
        "Windows · x86_64",
        "Desktop installer with a built-in node",
        "windows-x86_64-desktop-setup.exe",
        "setup.exe",
    ),
    (
        "Linux · x86_64",
        "Command-line node and wallet UI server",
        "linux-x86_64.tar.gz",
        "tar.gz",
    ),
    (
        "Linux · aarch64",
        "Command-line node and wallet UI server for ARM64 Linux",
        "linux-aarch64.tar.gz",
        "tar.gz",
    ),
]

MISSING_ROW = (
    '<tr><td colspan="3" class="pending">'
    "Release files have not been uploaded for this version yet.</td></tr>"
)


def format_size(size: int) -> str:
    return f"{size / 1048576:.1f} MB"


def release_rows(downloads: Path, version: str) -> list[str]:
    rows = []
    for title, description, suffix, label in ARTIFACTS:
        name = f"iuna-v{version}-{suffix}"
        path = downloads / name
        if not path.is_file():
            continue
        rows.append(
            "<tr>"
            f"<td><b>{html.escape(title)}</b><span>{html.escape(description)}</span></td>"
            f'<td class="size">{format_size(path.stat().st_size)}</td>'
            f'<td><a class="btn" href="/downloads/{html.escape(name)}">{html.escape(label)}</a></td>'
            "</tr>"
        )
    return rows or [MISSING_ROW]


def render(template: str, downloads: Path, version: str) -> str:
    if VERSION_PLACEHOLDER not in template:
        raise ValueError(f"template has no {VERSION_PLACEHOLDER} placeholder")
    if len(ROWS_RE.findall(template)) != 1:
        raise ValueError("template needs exactly one <tbody data-download-rows>")
    rows = ROW_INDENT + ROW_INDENT.join(release_rows(downloads, version))
    page = ROWS_RE.sub(lambda match: match.group(1) + rows + match.group(3), template)
    return page.replace(VERSION_PLACEHOLDER, html.escape(version))


def main() -> int:
    if len(sys.argv) != 5:
        print(
            f"Usage: {sys.argv[0]} <template> <downloads-dir> <version> <output>",
            file=sys.stderr,
        )
        return 2

    template, downloads, version, output = sys.argv[1:]
    version = version.removeprefix("v")
    if not re.fullmatch(r"\d+\.\d+\.\d+", version):
        print(f"error: not a release version: {version}", file=sys.stderr)
        return 1
    try:
        page = render(Path(template).read_text(encoding="utf-8"), Path(downloads), version)
    except (OSError, ValueError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    Path(output).write_text(page, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
