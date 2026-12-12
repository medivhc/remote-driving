$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')
# Requires the MSVC Rust toolchain, Visual Studio C++ tools, CMake and NASM.
cargo build --locked --release -p console --features bundled
if ($LASTEXITCODE -ne 0) { throw "Windows build failed" }
$Folder = Join-Path $PWD 'dist/windows'
New-Item -Force -ItemType Directory -Path "$Folder/configs", "$Folder/certs" | Out-Null
Copy-Item target/release/console.exe $Folder
Copy-Item configs/console.toml, configs/wheel.toml "$Folder/configs"
Copy-Item apps/console/assets/OFL.txt $Folder
Copy-Item README.md $Folder
Write-Output "Built $Folder. Provision the console certificate and edit configs/console.toml before use."

