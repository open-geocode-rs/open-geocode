#!/usr/bin/env python3
"""Build the pinned osmium executable for atom producer tests."""

import os
from pathlib import Path
import subprocess
import sys
import tarfile
from urllib.request import urlopen


def download_source(prefix, repo, revision):
    archive = f"https://codeload.github.com/{repo}/tar.gz/{revision}"
    with urlopen(archive, timeout=60) as response:
        with tarfile.open(fileobj=response, mode="r|gz") as source:
            source.extractall(prefix, filter="data")
    return prefix / f"{repo.split('/')[-1]}-{revision}"


def version_of(binary):
    try:
        return subprocess.check_output([binary, "--version"], text=True)
    except (OSError, subprocess.CalledProcessError):
        return None


def pinned(version):
    return version is not None and version.splitlines()[:2] == [
        "osmium version 1.19.0",
        "libosmium version 2.23.0",
    ]


def add_to_path(bin_dir):
    if github_path := os.environ.get("GITHUB_PATH"):
        with open(github_path, "a", encoding="utf-8") as path:
            print(bin_dir, file=path)


def main():
    if len(sys.argv) < 2:
        sys.exit("Usage: install_test_osmium.py PREFIX [--check | CMAKE_ARGS ...]")
    prefix = Path(sys.argv[1]).resolve()
    bin_dir = prefix / "bin"
    binary = bin_dir / ("osmium.exe" if os.name == "nt" else "osmium")
    if pinned(version := version_of(binary)):
        print(f"Reusing {binary}")
        print(version, end="")
        add_to_path(bin_dir)
        return
    if sys.argv[2:] == ["--check"]:
        sys.exit("No usable pinned osmium in cache")
    prefix.mkdir(parents=True, exist_ok=True)
    source = download_source(
        prefix, "osmcode/osmium-tool", "e2afb9420e489fa5c300b7e4b25b03f235602b93"
    )
    libosmium = download_source(
        prefix, "osmcode/libosmium", "9c49c960569c15dd09ff9eb9e9dce7f383ab6ed2"
    )
    protozero = download_source(
        prefix, "mapbox/protozero", "89a55ad2962cca3adbe8383a4b6d9a8411352ef2"
    )
    build = prefix / "build"
    subprocess.run(
        [
            "cmake",
            "-S",
            source,
            "-B",
            build,
            "-DCMAKE_BUILD_TYPE=Release",
            f"-DCMAKE_RUNTIME_OUTPUT_DIRECTORY={bin_dir.as_posix()}",
            f"-DCMAKE_RUNTIME_OUTPUT_DIRECTORY_RELEASE={bin_dir.as_posix()}",
            f"-DOSMIUM_INCLUDE_DIR={(libosmium / 'include').as_posix()}",
            f"-DPROTOZERO_INCLUDE_DIR={(protozero / 'include').as_posix()}",
            "-DCMAKE_DISABLE_FIND_PACKAGE_Git=ON",
            "-DBUILD_TESTING=OFF",
            *sys.argv[2:],
        ],
        check=True,
    )
    subprocess.run(
        ["cmake", "--build", build, "--config", "Release", "--target", "osmium"],
        check=True,
    )
    version = subprocess.check_output([binary, "--version"], text=True)
    print(version, end="")
    if not pinned(version):
        sys.exit("Unexpected osmium-tool or libosmium version")
    add_to_path(bin_dir)


if __name__ == "__main__":
    main()
