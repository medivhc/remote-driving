#!/usr/bin/env bash
# Package from an explicit allow-list. Never archive certs/, logs/ or user changes.
set -euo pipefail
cd "$(dirname "$0")/.."
scripts/build.sh
if ! command -v cargo >/dev/null; then source "$HOME/.cargo/env"; fi
mkdir -p dist
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
linux="$stage/remote-driving-linux-x64"
win="$stage/remote-driving-windows-x64"
mkdir -p "$linux"/{bin,configs,scripts}
cp target/release/{cloud,console,netem,vehicle} "$linux/bin/"
cp scripts/{demo.sh,certs.sh,check.py,radio.py,compare_mobile.py,mobile.html,lab.py,lab_report.py,lab_audit.py,lab_calibrate.py,lab.html,lab_review.html,test_lab.py} "$linux/scripts/"
git archive HEAD configs | tar -x -C "$linux"
python3 scripts/notices.py > "$stage/THIRD-PARTY.txt"
add_docs() {
  git archive HEAD README.md docs apps/console/assets/OFL.txt | tar -x -C "$1"
  cp "$stage/THIRD-PARTY.txt" "$1/"
}
add_docs "$linux"
tar -C "$stage" -czf dist/remote-driving-linux-x64.tar.gz remote-driving-linux-x64
git archive --format=zip --prefix=remote-driving/ --output=dist/remote-driving-source.zip HEAD
git bundle create dist/remote-driving.bundle HEAD refs/heads/main
git bundle verify dist/remote-driving.bundle
if [[ -f dist/windows/console.exe ]]; then
  mkdir -p "$win"/{certs,configs}
  cp dist/windows/console.exe "$win/"
  if [[ -f dist/windows/SDL2.dll ]]; then
    cp dist/windows/{SDL2.dll,SDL2-LICENSE.txt,libgcc_s_seh-1.dll,libstdc++-6.dll,libwinpthread-1.dll} "$win/"
    cp "${MINGW_COPYRIGHT:-/usr/share/doc/mingw-w64-common/copyright}" "$win/MINGW-NOTICES.txt"
    cp /usr/share/doc/libstdc++6/copyright "$win/GCC-NOTICES.txt"
    cp /usr/share/common-licenses/GPL-3 "$win/GPL-3.txt"
  fi
  git archive HEAD configs/console.toml configs/wheel.toml | tar -x -C "$win"
  add_docs "$win"
  (cd "$stage" && zip -qr client.zip remote-driving-windows-x64)
  mv "$stage/client.zip" dist/remote-driving-windows-x64.zip
fi
(cd dist && sha256sum remote-driving* > SHA256SUMS)
