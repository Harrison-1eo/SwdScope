#!/usr/bin/env python3
"""Validate the checked-in third-party notices against the locked dependency graph.

The compact `THIRD_PARTY_NOTICES.md` is the reviewed source of truth. This
checker keeps its package table in sync with Cargo metadata, verifies that the
license sections cover every supported SPDX alternative, and checks the
attribution references. It also enforces the single-source legal layout: no
per-crate copies or vendored third-party license tree may reappear.

Usage:
    python3 scripts/check_third_party_notices.py
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent
NOTICE = ROOT / "THIRD_PARTY_NOTICES.md"

CANONICAL_ROOT_FILES = (
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "LICENSES/MPL-2.0.txt",
    "LICENSES/SOURCE-OFFER.md",
    "THIRD_PARTY_NOTICES.md",
)
ALLOWED_LICENSE_DIRECTORY_ENTRIES = frozenset({"MPL-2.0.txt", "SOURCE-OFFER.md"})

# These are the license alternatives this project relies on. An expression may
# also offer another alternative (for example Unlicense or a copyleft option);
# that option is not relied on and has no reproduced text.
KNOWN_TOKENS = frozenset(
    {
        "Apache-2.0",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "BSL-1.0",
        "CC0-1.0",
        "ISC",
        "MIT",
        "MPL-2.0",
        "OFL-1.1",
        "Ubuntu-font-1.0",
        "Unicode-3.0",
        "Zlib",
    }
)
LINKED_LICENSE_FILES = {
    "MIT": "LICENSE-MIT",
    "Apache-2.0": "LICENSE-APACHE",
    "MPL-2.0": "LICENSES/MPL-2.0.txt",
}
_CRATE_LICENSE_PREFIXES = (
    "LICENSE",
    "LICENCE",
    "COPYING",
    "NOTICE",
    "THIRD_PARTY",
    "SOURCE-OFFER",
)
_SPDX_IDENTIFIER = re.compile(r"[A-Za-z0-9][A-Za-z0-9.+\-]*")
_FONT_ATTRIBUTIONS = (
    "The work in the Hack project is Copyright 2018 Source Foundry Authors",
    "Bitstream Vera Sans Mono Copyright 2003 Bitstream Inc.",
    "Copyright (c) 2014 John Slegers",
    "SIL OPEN FONT LICENSE Version 1.1",
    "UBUNTU FONT LICENCE Version 1.0",
)


class NoticeError(ValueError):
    pass


def load_cargo_metadata(manifest: Path) -> dict:
    base = [
        "cargo",
        "metadata",
        "--locked",
        "--format-version",
        "1",
        "--manifest-path",
        str(manifest),
    ]
    try:
        raw = subprocess.check_output(
            [*base[:3], "--offline", *base[3:]],
            text=True,
            encoding="utf-8",
            stderr=subprocess.PIPE,
        )
    except FileNotFoundError:
        sys.exit("error: cargo was not found in PATH")
    except subprocess.CalledProcessError:
        # A fresh CI checkout may not yet have unpacked every target-specific
        # package (for example objc2 on Linux). Fetch all locked packages and
        # retry offline so the comparison covers every platform.
        try:
            subprocess.run(
                ["cargo", "fetch", "--locked", "--manifest-path", str(manifest)],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
            )
            raw = subprocess.check_output(
                [*base[:3], "--offline", *base[3:]],
                text=True,
                encoding="utf-8",
                stderr=subprocess.PIPE,
            )
        except (subprocess.CalledProcessError, FileNotFoundError) as error:
            detail = getattr(error, "stderr", None) or str(error)
            sys.exit(f"error: could not read locked Cargo metadata.\n{detail.strip()}")
    return json.loads(raw)


def tokenize_spdx(name: str, expression: str) -> list[str]:
    """Tokenize a full SPDX expression without silently skipping punctuation."""
    tokens: list[str] = []
    position = 0
    while position < len(expression):
        char = expression[position]
        if char.isspace():
            position += 1
        elif char in "()":
            tokens.append(char)
            position += 1
        elif char == "/":  # Legacy crates.io alternative separator.
            tokens.append("OR")
            position += 1
        else:
            match = _SPDX_IDENTIFIER.match(expression, position)
            if match is None:
                raise NoticeError(
                    f"{name}: unexpected character {char!r} in {expression!r}"
                )
            tokens.append(match.group(0))
            position = match.end()
    if not tokens:
        raise NoticeError(f"{name}: empty license expression")
    return tokens


def parse_spdx_alternatives(name: str, expression: str) -> list[set[str]]:
    """Parse an SPDX expression to disjunctive normal form, strictly."""
    if not expression.strip():
        raise NoticeError(f"{name}: empty license expression")
    tokens = tokenize_spdx(name, expression)
    position = 0

    def factor() -> list[set[str]]:
        nonlocal position
        if position >= len(tokens) or tokens[position] in {"AND", "OR", "WITH", ")"}:
            raise NoticeError(f"{name}: malformed license expression {expression!r}")
        token = tokens[position]
        position += 1
        if token == "(":
            value = disjunction()
            if position >= len(tokens) or tokens[position] != ")":
                raise NoticeError(f"{name}: unbalanced parentheses in {expression!r}")
            position += 1
            return value
        if position < len(tokens) and tokens[position] == "WITH":
            position += 1
            if (
                position >= len(tokens)
                or tokens[position] in {"(", ")", "AND", "OR", "WITH"}
            ):
                raise NoticeError(f"{name}: malformed SPDX WITH clause in {expression!r}")
            exception = tokens[position]
            position += 1
            return [{f"{token} WITH {exception}"}]
        return [{token}]

    def conjunction() -> list[set[str]]:
        nonlocal position
        alternatives = factor()
        while position < len(tokens) and tokens[position] == "AND":
            position += 1
            right = factor()
            alternatives = [left | other for left in alternatives for other in right]
        return alternatives

    def disjunction() -> list[set[str]]:
        nonlocal position
        alternatives = conjunction()
        while position < len(tokens) and tokens[position] == "OR":
            position += 1
            alternatives += conjunction()
        return alternatives

    result = disjunction()
    if position != len(tokens):
        raise NoticeError(f"{name}: malformed license expression {expression!r}")
    return result


def supported_license_tokens(name: str, expression: str) -> set[str]:
    """Return the union of license tokens in all supported OR alternatives."""
    alternatives = parse_spdx_alternatives(name, expression)
    supported = [
        alternative
        for alternative in alternatives
        if alternative and all(token in KNOWN_TOKENS for token in alternative)
    ]
    if not supported:
        raise NoticeError(
            f"{name}: no supported license alternative in {expression!r}; "
            "add its verified text and update KNOWN_TOKENS before relying on it"
        )
    return set().union(*supported)


def canonical_root_problems(root: Path = ROOT) -> list[str]:
    """Return missing/empty root legal files and a wrong root Apache text."""
    problems: list[str] = []
    for relative in CANONICAL_ROOT_FILES:
        try:
            payload = (root / relative).read_bytes()
        except OSError:
            problems.append(f"missing canonical root legal file: {relative}")
            continue
        if not payload:
            problems.append(f"empty canonical root legal file: {relative}")
    try:
        apache = (root / "LICENSE-APACHE").read_bytes()
    except OSError:
        pass
    else:
        expected = "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30"
        if hashlib.sha256(apache).hexdigest() != expected:
            problems.append("LICENSE-APACHE is not the verbatim apache.org text")
    return problems


def find_duplicate_crate_licenses(
    crate_directories: list[Path], root: Path = ROOT
) -> list[str]:
    """Report license/notice entries repeated inside a workspace crate."""
    duplicates: list[str] = []
    for directory in crate_directories:
        if not directory.is_dir():
            continue
        for entry in sorted(directory.iterdir(), key=lambda path: path.name):
            if entry.name.upper().startswith(_CRATE_LICENSE_PREFIXES):
                duplicates.append(
                    entry.relative_to(root).as_posix()
                    if entry.is_relative_to(root)
                    else str(entry)
                )
    return duplicates


def workspace_crate_directories(metadata: dict) -> list[Path]:
    members = set(metadata["workspace_members"])
    return sorted(
        {
            Path(package["manifest_path"]).parent
            for package in metadata["packages"]
            if package["id"] in members
        },
        key=lambda path: path.as_posix(),
    )


def validate_license_directory(root: Path = ROOT) -> list[str]:
    """The only LICENSES entries are the MPL text and its source offer."""
    directory = root / "LICENSES"
    if not directory.is_dir():
        return ["LICENSES directory is missing"]
    entries = {entry.name for entry in directory.iterdir()}
    unexpected = sorted(entries - ALLOWED_LICENSE_DIRECTORY_ENTRIES)
    missing = sorted(ALLOWED_LICENSE_DIRECTORY_ENTRIES - entries)
    if unexpected:
        return [
            "unexpected entries under LICENSES (the vendored third-party tree was "
            f"removed): {', '.join(unexpected)}"
        ]
    if missing:
        return [f"missing LICENSES entries: {', '.join(missing)}"]
    return []


def parse_packages(section: str) -> list[tuple[str, str, str, list[str]]]:
    """Parse the package table rows: name, version, license expression, notice IDs."""
    rows: list[tuple[str, str, str, list[str]]] = []
    seen: set[tuple[str, str]] = set()
    for line in section.splitlines():
        if not line.startswith("| `"):
            continue
        match = re.fullmatch(r"\| `([^`]+)` \| ([^|]+) \| ([^|]+) \| ([^|]+) \|", line)
        if match is None:
            raise NoticeError(f"malformed package row: {line}")
        name, version, license_expr, references = match.groups()
        version = version.strip()
        license_expr = license_expr.strip()
        references = references.strip()
        if (name, version) in seen:
            raise NoticeError(f"duplicate package row: {name} {version}")
        seen.add((name, version))
        attribution_ids: list[str] = []
        if references != "—":
            for reference in references.split(", "):
                ref = re.fullmatch(r"\[(A\d{4})\]\(#notice-(a\d{4})\)", reference)
                if ref is None or ref.group(1).lower() != ref.group(2):
                    raise NoticeError(
                        f"{name} {version}: malformed attribution reference {reference!r}"
                    )
                attribution_ids.append(ref.group(1))
        if len(attribution_ids) != len(set(attribution_ids)):
            raise NoticeError(f"{name} {version}: duplicate attribution reference")
        rows.append((name, version, license_expr, attribution_ids))
    return rows


def _split_markdown_sections(notice: str) -> tuple[str, str, str]:
    """Return the package, license-text, and attribution sections."""
    packages_marker = "\n## Packages\n\n"
    licenses_marker = "\n## License texts\n\n"
    attribution_marker = "\n## Attribution notices\n\n"
    if notice.count(packages_marker) != 1:
        raise NoticeError("notice must contain exactly one '## Packages' section")
    if notice.count(licenses_marker) != 1:
        raise NoticeError("notice must contain exactly one '## License texts' section")
    if notice.count(attribution_marker) != 1:
        raise NoticeError("notice must contain exactly one '## Attribution notices' section")
    packages = notice.split(packages_marker, 1)[1].split(licenses_marker, 1)[0]
    licenses = notice.split(licenses_marker, 1)[1].split(attribution_marker, 1)[0]
    attributions = notice.split(attribution_marker, 1)[1]
    return packages, licenses, attributions


def parse_license_sections(section: str) -> dict[str, str]:
    matches = list(re.finditer(r"(?m)^### ([^\n]+)\n", section))
    if not matches:
        raise NoticeError("no license text sections found")
    result: dict[str, str] = {}
    for index, match in enumerate(matches):
        name = match.group(1).strip()
        if name in result:
            raise NoticeError(f"duplicate license text section: {name}")
        end = matches[index + 1].start() if index + 1 < len(matches) else len(section)
        result[name] = section[match.end() : end].strip()
    return result


def _fenced_text(section: str) -> str | None:
    match = re.fullmatch(
        r"(?P<fence>`{3,})text\n(?P<body>.*)\n(?P=fence)", section, re.S
    )
    if match is None:
        return None
    body = match.group("body")
    return body if body.strip() else None


def parse_attribution_blocks(section: str) -> dict[str, str]:
    """Parse the anchored attribution records in the attribution section."""
    marker = re.compile(
        r"(?m)^<a id=\"notice-(a\d{4})\"></a>\n\*\*(A\d{4})\*\*\n\n"
    )
    matches = list(marker.finditer(section))
    if not matches:
        raise NoticeError("no attribution records found")
    blocks: dict[str, str] = {}
    for index, match in enumerate(matches):
        identifier = match.group(2)
        if match.group(1) != identifier.lower():
            raise NoticeError(f"{identifier}: anchor/ID mismatch")
        if identifier in blocks:
            raise NoticeError(f"duplicate attribution record: {identifier}")
        end = matches[index + 1].start() if index + 1 < len(matches) else len(section)
        body = section[match.end() : end].strip()
        if not body:
            raise NoticeError(f"{identifier}: empty attribution record")
        if body.startswith("```"):
            fenced = _fenced_text(body)
            if not fenced:
                raise NoticeError(f"{identifier}: malformed attribution code block")
            body = fenced
        elif "\n" in body:
            raise NoticeError(f"{identifier}: multi-line attribution must be fenced")
        blocks[identifier] = body
    expected_ids = [f"A{index:04d}" for index in range(1, len(blocks) + 1)]
    if list(blocks) != expected_ids:
        raise NoticeError("attribution record IDs must be consecutive from A0001")
    return blocks


def validate_notice(metadata: dict, notice: str) -> None:
    """Validate the notice's table, license coverage, and attribution records."""
    workspace_members = set(metadata["workspace_members"])
    packages = sorted(
        (
            package
            for package in metadata["packages"]
            if package["id"] not in workspace_members
        ),
        key=lambda package: (
            package["name"].lower(),
            package["name"],
            package["version"],
        ),
    )
    expected = [
        (
            package["name"],
            package["version"],
            package.get("license") or "(not declared)",
        )
        for package in packages
    ]
    package_section, license_section, attribution_section = (
        _split_markdown_sections(notice)
    )
    rows = parse_packages(package_section)
    actual = [(name, version, license_expr) for name, version, license_expr, _ in rows]
    if actual != expected:
        expected_set, actual_set = set(expected), set(actual)
        missing = sorted(expected_set - actual_set)
        stale = sorted(actual_set - expected_set)
        details = []
        if missing:
            details.append(f"missing rows: {missing[:5]}")
        if stale:
            details.append(f"stale/unexpected rows: {stale[:5]}")
        if not details:
            details.append("row ordering differs from the canonical Cargo order")
        raise NoticeError(
            "package table does not match locked Cargo metadata: " + "; ".join(details)
        )

    declared_count = re.search(r"Third-party packages: \*\*(\d+)\*\*", notice)
    if declared_count is None or int(declared_count.group(1)) != len(rows):
        raise NoticeError("the package count summary is missing or stale")

    required_tokens: set[str] = set()
    for package in packages:
        expression = package.get("license") or "(not declared)"
        required_tokens.update(
            supported_license_tokens(
                f"{package['name']} {package['version']}", expression
            )
        )
    sections = parse_license_sections(license_section)
    missing_sections = sorted(required_tokens - set(sections))
    stale_sections = sorted(set(sections) - required_tokens)
    if missing_sections:
        raise NoticeError(
            "missing license text section(s): " + ", ".join(missing_sections)
        )
    if stale_sections:
        raise NoticeError(
            "unused license text section(s): " + ", ".join(stale_sections)
        )
    for token, section in sections.items():
        linked_file = LINKED_LICENSE_FILES.get(token)
        if linked_file:
            if f"]({linked_file})" not in section:
                raise NoticeError(
                    f"license section {token}: missing link to {linked_file}"
                )
            if not (ROOT / linked_file).is_file():
                raise NoticeError(f"linked license file is missing: {linked_file}")
        elif _fenced_text(section) is None:
            raise NoticeError(f"license section {token}: missing complete text block")
    if "](LICENSES/SOURCE-OFFER.md)" not in sections.get("MPL-2.0", ""):
        raise NoticeError("MPL-2.0 section: missing link to the source offer")

    blocks = parse_attribution_blocks(attribution_section)
    referenced: set[str] = set()
    for name, version, _, attribution_ids in rows:
        for identifier in attribution_ids:
            if identifier not in blocks:
                raise NoticeError(
                    f"{name} {version}: unknown attribution record {identifier}"
                )
            referenced.add(identifier)
    if referenced != set(blocks):
        raise NoticeError(
            "unreferenced attribution record(s): "
            + ", ".join(sorted(set(blocks) - referenced)[:10])
        )
    normalized_blocks = {" ".join(block.split()) for block in blocks.values()}
    if len(normalized_blocks) != len(blocks):
        raise NoticeError("duplicate attribution record text")
    declared_records = re.search(r"Attribution records: \*\*(\d+)\*\*", notice)
    if declared_records is None or int(declared_records.group(1)) != len(blocks):
        raise NoticeError("the attribution record count summary is missing or stale")

    if "epaint_default_fonts" in {row[0] for row in rows}:
        for required in _FONT_ATTRIBUTIONS:
            if required not in notice:
                raise NoticeError(
                    f"bundled-font attribution is missing required text: {required!r}"
                )

    layout_problems = canonical_root_problems() + validate_license_directory()
    duplicates = find_duplicate_crate_licenses(workspace_crate_directories(metadata))
    if duplicates:
        layout_problems.append(
            "duplicate per-crate license/notice entries: " + ", ".join(duplicates)
        )
    if layout_problems:
        raise NoticeError("\n".join(layout_problems))


def run_self_tests() -> None:
    """Cheap parser and layout regression tests run before every check."""
    assert parse_spdx_alternatives("ok", "MIT OR Apache-2.0") == [
        {"MIT"},
        {"Apache-2.0"},
    ]
    assert parse_spdx_alternatives("ok", "MIT/Apache-2.0") == [
        {"MIT"},
        {"Apache-2.0"},
    ]
    assert parse_spdx_alternatives(
        "ok", "(MIT OR Apache-2.0) AND OFL-1.1"
    ) == [{"MIT", "OFL-1.1"}, {"Apache-2.0", "OFL-1.1"}]
    assert supported_license_tokens("ok", "Unlicense OR MIT") == {"MIT"}
    assert supported_license_tokens(
        "ok", "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT"
    ) == {"Apache-2.0", "MIT"}
    assert supported_license_tokens("ok", "MIT OR GPL-3.0-only") == {"MIT"}
    for bad in ("", "MIT OR", "MIT AND (Apache-2.0", "MIT ???", "GPL-3.0-only"):
        try:
            supported_license_tokens("bad", bad)
        except NoticeError:
            pass
        else:
            raise AssertionError(f"invalid license expression was accepted: {bad!r}")
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        (root / "LICENSES").mkdir()
        (root / "LICENSES" / "MPL-2.0.txt").write_text("m", encoding="utf-8")
        (root / "LICENSES" / "SOURCE-OFFER.md").write_text("s", encoding="utf-8")
        assert validate_license_directory(root) == []
        (root / "LICENSES" / "third-party").mkdir()
        assert "unexpected entries under LICENSES" in validate_license_directory(root)[0]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        help="accepted for compatibility; validation is always performed",
    )
    parser.parse_args()
    run_self_tests()
    metadata = load_cargo_metadata(ROOT / "Cargo.toml")
    try:
        notice = NOTICE.read_text(encoding="utf-8")
        validate_notice(metadata, notice)
    except (OSError, NoticeError) as error:
        sys.exit(f"error: {error}")
    count = len(notice.splitlines())
    print(
        f"{NOTICE.name}: valid ({count:,} lines; locked dependency table, "
        "license coverage, attribution references, and single-source layout checked)"
    )


if __name__ == "__main__":
    main()
