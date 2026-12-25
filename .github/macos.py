"""Build the tagged source on a GitHub-hosted Apple Silicon runner."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


# The exporter inserts the same pinned setup and disk-image scripts used for candidates.
PREPARE = r"""
#!/bin/bash
set -euo pipefail
(
set -euo pipefail
{
  echo "ZIG_GLOBAL_CACHE_DIR=$RUNNER_TEMP/station-zig-global"
  echo "ZIG_LOCAL_CACHE_DIR=$RUNNER_TEMP/station-zig-local"
} >> "$GITHUB_ENV"
/usr/bin/xcrun --sdk macosx --show-sdk-path
root="$RUNNER_TEMP/station-native"
mkdir -p "$root"
brew install gettext graphviz sccache libfido2
python3 -m venv "$root/venv"
"$root/venv/bin/pip" install 'scons==4.9.1'
for spec in 'ghostty-org/ghostty ghostty 83fb95624b0439ee660c2679b43b38c8b63769cd' 'godotengine/godot godot ed1daf0bf001b61586d9930840f2f1394092c079'; do
  read -r repo dir sha <<< "$spec"
  git init "$root/$dir"
  git -C "$root/$dir" remote add origin "https://github.com/$repo.git"
  git -C "$root/$dir" fetch --depth 1 origin "$sha"
  git -C "$root/$dir" checkout --detach FETCH_HEAD
  test "$(git -C "$root/$dir" rev-parse HEAD)" = "$sha"
done
curl --fail --location --retry 3 https://ziglang.org/download/0.17.0/zig-aarch64-macos-0.17.0.tar.xz -o "$root/zig.tar.xz"
echo "b607e9b9234790a008116ae5bdb71c6243b84b9fb42a53a9e70fde41c06c536a  $root/zig.tar.xz" | shasum -a 256 -c -
tar -xJf "$root/zig.tar.xz" -C "$root"
curl --fail --location --retry 3 https://github.com/godotengine/godot/releases/download/4.7.2-stable/Godot_v4.7.2-stable_macos.universal.zip -o "$root/godot.zip"
echo "c58a24e31d720be9d62f60cb5627c4e695fb72f21b0cfe1bc9ccaa9a3b3ba63e  $root/godot.zip" | shasum -a 256 -c -
ditto -xk "$root/godot.zip" "$root/editor"
rustup target add aarch64-apple-darwin
{
  echo "POLAR_STATION_GHOSTTY_CHECKOUT=$root/ghostty"
  echo "POLAR_STATION_ZIG=$root/zig-aarch64-macos-0.17.0/zig"
  echo "POLAR_STATION_MSGFMT=$(brew --prefix gettext)/bin/msgfmt"
  echo "POLAR_GRAPHICS_GODOT_CHECKOUT=$root/godot"
  echo "POLAR_GRAPHICS_SCONS=$root/venv/bin/scons"
  echo "POLAR_GRAPHICS_EDITOR=$root/editor/Godot.app/Contents/MacOS/Godot"
  echo "POLAR_GRAPHICS_GRAPHVIZ=$(brew --prefix graphviz)"
} >> "$GITHUB_ENV"
sw_vers
xcodebuild -version
brew list --versions graphviz gettext sccache libfido2
)

(
set -euo pipefail
probe="$RUNNER_TEMP/station-zig-probe"
mkdir -p "$probe"
printf 'const std = @import("std"); pub fn build(b: *std.Build) void { _ = b; }\n' > "$probe/build.zig"
cd "$probe"
"$POLAR_STATION_ZIG" build --help > /dev/null
)
"""
PACKAGE = r"""
#!/bin/sh
# Package a pre-built, already signed Polar Station app without an Apple account.
# This script does not sign, notarize, build, upload, or disable Gatekeeper.
set -eu

usage() {
    echo 'usage: package_macos_free.sh --app "/path/Polar Station.app" --output /path/Polar-Station-unnotarized.dmg' >&2
    exit 64
}

app=
output=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --app) [ "$#" -ge 2 ] || usage; app=$2; shift 2 ;;
        --output) [ "$#" -ge 2 ] || usage; output=$2; shift 2 ;;
        *) usage ;;
    esac
done
[ -n "$app" ] && [ -n "$output" ] || usage
[ "$(uname -s)" = Darwin ] || {
    echo 'DMG packaging requires macOS and hdiutil.' >&2
    exit 65
}
[ -d "$app/Contents" ] && [ -f "$app/Contents/Info.plist" ] || {
    echo 'Input is not a macOS .app bundle.' >&2
    exit 66
}
[ ! -e "$output" ] && [ ! -L "$output" ] || {
    echo "Output exists; refusing to overwrite: $output" >&2
    exit 67
}
case "$output" in
    /*) ;;
    *) echo 'Output must be an absolute path.' >&2; exit 68 ;;
esac
case "$output" in
    *.dmg) ;;
    *) echo 'Output filename must end with .dmg.' >&2; exit 69 ;;
esac

/usr/bin/codesign --verify --deep --strict "$app" || {
    echo 'App code signature invalid. First build and sign the app (ad hoc: codesign -s -) on a Mac.' >&2
    exit 70
}

# The build pipeline must disable the Companion listener before this step.
# A correctly signed build cannot be silently changed during packaging.
stage=$(mktemp -d "${TMPDIR:-/tmp}/polar-station-dmg.XXXXXXXX")
cleanup() { rm -rf -- "$stage"; }
trap cleanup EXIT HUP INT TERM
mkdir "$stage/volume"
/usr/bin/ditto --rsrc --extattr "$app" "$stage/volume/Polar Station.app"
ln -s /Applications "$stage/volume/Applications"
/usr/bin/hdiutil create -quiet -format UDZO -volname 'Polar Station' \
    -srcfolder "$stage/volume" "$stage/Polar-Station.dmg"
/usr/bin/hdiutil verify -quiet "$stage/Polar-Station.dmg"
/bin/mv -n "$stage/Polar-Station.dmg" "$output"
[ -f "$output" ] || {
    echo "DMG did not appear at $output" >&2
    exit 71
}
/usr/bin/shasum -a 256 "$output"
printf 'STATION_SIZE app_disk_kib=%s dmg_bytes=%s\n' \
    "$(/usr/bin/du -sk "$app" | cut -f1)" "$(/usr/bin/stat -f %z "$output")"
echo 'UNNOTARIZED: Gatekeeper may require System Settings > Privacy & Security > Open Anyway.'
"""


def run(*command, **kwargs):
    subprocess.run([str(arg) for arg in command], check=True, **kwargs)


def prepare_arocc(source, work, zig):
    # Zig 0.17 expects a materialized package under this hash. Its global
    # fetch archive from codeload can retain an extra top-level directory.
    package_hash = 'aro-0.0.0-JSD1QtuBNwCASyBtNF3pqTl_W3oAJQGEVyFAtrBSE_Pa'
    packages = source / 'target/polar-station/native/macos/ghostty/zig-pkg'
    destination = packages / package_hash
    if (destination / 'build.zig').is_file():
        return
    archive = work / 'arocc.tar.gz'
    run('curl', '--fail', '--location', '--retry', '3', '--max-time', '90',
        'https://codeload.github.com/Vexu/arocc/tar.gz/d0c8c4d9c55daa7ef6e40cf0f630a5b5e900989b',
        '--output', archive)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != '423d54bb68d08b457459e9467832ddf8049611563ebb0fef9867e13d94513d98':
        raise ValueError('unexpected arocc source archive')
    packages.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=packages) as temporary:
        tree = Path(temporary) / 'source'
        tree.mkdir()
        run('tar', '-xzf', archive, '-C', tree, '--strip-components', '1')
        computed = subprocess.check_output([zig, 'fetch', tree], text=True)
        if computed.strip() != package_hash:
            raise ValueError('arocc source differs from the translate-c package hash')
        tree.rename(destination)


def build_arguments(entry):
    sdk = Path('/Library/Developer/CommandLineTools/SDKs/MacOSX15.sdk')
    if not sdk.is_dir():
        sdk = Path(subprocess.check_output(['xcrun', '--sdk', 'macosx', '--show-sdk-path'], text=True).strip())
    arguments = [str(entry), '--ghostty', os.environ['POLAR_STATION_GHOSTTY_CHECKOUT'],
                '--godot', os.environ['POLAR_GRAPHICS_GODOT_CHECKOUT'],
                '--editor', os.environ['POLAR_GRAPHICS_EDITOR'],
                '--graphviz', os.environ['POLAR_GRAPHICS_GRAPHVIZ'],
                '--zig', os.environ['POLAR_STATION_ZIG'], '--sdk', str(sdk), '--jobs', '3']
    os.environ['PATH'] = str(Path(os.environ['POLAR_GRAPHICS_SCONS']).parent) + os.pathsep + \
        str(Path(os.environ['POLAR_STATION_MSGFMT']).parent) + os.pathsep + os.environ['PATH']
    return arguments


def verify(root, tag, commit):
    if not re.fullmatch(r'v(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}', tag):
        raise ValueError('Expected a release version tag')
    head = subprocess.check_output(['git', '-C', root, 'rev-parse', 'HEAD'], text=True).strip()
    if head != commit:
        raise ValueError('Checkout differs from the pushed commit')
    manifest = json.loads((root / 'PUBLIC_SOURCE_MANIFEST.json').read_text())
    entry = (root / 'build-macos.py').read_text()
    versions = re.findall(r"^STATION_VERSION = '([^']+)'$", entry, re.M)
    if manifest.get('station_version') != tag or versions != [tag[1:]]:
        raise ValueError('Tag, export manifest and application version must match')


def main(operation):
    root = Path(__file__).resolve().parents[1]
    work = Path(os.environ['RUNNER_TEMP'])
    verify(root, 'v0.4.0', os.environ['GITHUB_SHA'])
    if os.environ.get('GH_TOKEN') or os.environ.get('GITHUB_TOKEN'):
        raise ValueError('Do not pass repository credentials to the build')
    if operation == 'prepare':
        run('bash', '-s', input=PREPARE, text=True)
        return
    if operation != 'build':
        raise ValueError('Expected prepare or build')
    prepare_arocc(root, work, os.environ['POLAR_STATION_ZIG'])
    run(sys.executable, *build_arguments(root / 'build-macos.py'), cwd=root)
    app = root / 'target/macos/Release/Polar Station.app'
    notices = app / 'Contents/Resources/ThirdPartyNotices.txt'
    if notices.is_symlink() or not notices.is_file() or not notices.stat().st_size:
        raise ValueError('Missing combined notices in the signed app')
    dmg = work / 'Polar-Station-macOS-arm64-UNNOTARIZED.dmg'
    run('bash', '-s', '--', '--app', app, '--output', dmg, input=PACKAGE, text=True)
    with dmg.open('rb') as stream:
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    (work / 'SHA256SUMS').write_text(f'{digest}  {dmg.name}\n')


if __name__ == '__main__':
    main(sys.argv[1])
