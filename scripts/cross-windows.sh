#!/usr/bin/env bash
# Build the GNU Windows client on a Linux x86_64 host with MinGW and the SDL2 development archive.
set -euo pipefail
cd "$(dirname "$0")/.."
: "${SDL2_MINGW:?Set SDL2_MINGW to the root of SDL2-devel-*-mingw}"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L native=$SDL2_MINGW/x86_64-w64-mingw32/lib"
cargo build --release --locked --target x86_64-pc-windows-gnu -p console -j 2
folder=dist/windows
mkdir -p "$folder"/{configs,certs}
cp "${CARGO_TARGET_DIR:-target}/x86_64-pc-windows-gnu/release/console.exe" "$folder/"
cp "$SDL2_MINGW/x86_64-w64-mingw32/bin/SDL2.dll" "$folder/"
cp "$SDL2_MINGW/LICENSE.txt" "$folder/SDL2-LICENSE.txt"
for file in libstdc++-6.dll libgcc_s_seh-1.dll libwinpthread-1.dll; do
  from=$(x86_64-w64-mingw32-g++ -print-file-name="$file")
  cp "$from" "$folder/$file"
  x86_64-w64-mingw32-strip --strip-debug "$folder/$file"
done
cp apps/console/assets/OFL.txt "$folder"
cp configs/{console,wheel}.toml "$folder/configs/"
x86_64-w64-mingw32-objdump -p "$folder/console.exe" | grep 'DLL Name'

