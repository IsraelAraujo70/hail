#!/usr/bin/env python3
"""Release versions.

  release-version.py          print the next patch release (above Cargo.toml and every v* tag),
                              or validate RELEASE_VERSION when set (test prereleases: 0.x.y-rc.N)
  release-version.py set X    write X into Cargo.toml and Cargo.lock (so `cargo --locked` still passes)
"""
import os
import re
import subprocess
import sys
from pathlib import Path


def version():
    requested = os.environ.get('RELEASE_VERSION', '')
    if requested:
        if not re.fullmatch(r'0\.\d+\.\d+-rc\.\d+', requested):
            raise SystemExit('Manual releases must be 0.x.y-rc.N')
        return requested
    tags = subprocess.check_output(['git', 'tag', '--list', 'v*'], text=True)
    versions = [tuple(map(int, match.groups())) for tag in tags.splitlines()
                if (match := re.fullmatch(r'v(\d+)\.(\d+)\.(\d+)', tag))]
    current = tuple(map(int, re.search(r'(?m)^version = "(\d+\.\d+\.\d+)"', Path('Cargo.toml').read_text())[1].split('.')))
    major, minor, patch = max([current, *versions])
    return f'{major}.{minor}.{patch + 1}'


def set_version(chosen):
    for path, pattern in (('Cargo.toml', r'(?m)^version = "[^"]+"'),
                          ('Cargo.lock', r'(?<=name = "voice-browser"\n)version = "[^"]+"')):
        file = Path(path)
        text, count = re.subn(pattern, f'version = "{chosen}"', file.read_text(), count=1)
        if count != 1:
            raise SystemExit(f'no version to set in {path}')
        file.write_text(text)


if __name__ == '__main__':
    if sys.argv[1:2] == ['set']:
        set_version(sys.argv[2])
    else:
        print(version())
