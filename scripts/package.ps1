# Збирає реліз: dist/pdf_workstation-vX.Y.Z-windows-x64.zip і dist/SHA256SUMS.txt.
# Запуск: powershell -ExecutionPolicy Bypass -File scripts/package.ps1 [-SkipBuild]
param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$metadata = cargo metadata --format-version 1 --no-deps --manifest-path "$root\Cargo.toml" | ConvertFrom-Json
if ($LASTEXITCODE) { throw 'cargo metadata: помилка' }
$version = ($metadata.packages | Where-Object name -eq 'pdf_workstation').version
if ($env:GITHUB_REF_TYPE -eq 'tag' -and $env:GITHUB_REF_NAME -ne "v$version") {
    throw "Тег $env:GITHUB_REF_NAME не відповідає версії $version у Cargo.toml"
}
if (-not $SkipBuild) {
    cargo build --release --locked --manifest-path "$root\Cargo.toml"
    if ($LASTEXITCODE) { throw 'cargo build: помилка' }
}
$release = Join-Path $metadata.target_directory 'release'
$dist = Join-Path $root 'dist'
$stage = Join-Path $dist 'files'
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Force "$stage\tessdata", "$stage\licenses" | Out-Null
foreach ($name in 'pdf_workstation.exe', 'kep_helper.exe', 'pdfium.dll', 'tesseract50.dll', 'leptonica-1.82.0.dll') {
    Copy-Item (Join-Path $release $name) $stage
}
Copy-Item "$release\tessdata\*.traineddata" "$stage\tessdata"
Copy-Item "$root\libs\*.LICENSE.txt" "$stage\licenses"

$archive = Join-Path $dist "pdf_workstation-v$version-windows-x64.zip"
if (Test-Path $archive) { Remove-Item $archive }
# Compress-Archive у Windows PowerShell записує шляхи зі зворотними скісними рисками, тому без нього.
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$zip = [IO.Compression.ZipFile]::Open($archive, 'Create')
try {
    foreach ($file in Get-ChildItem $stage -Recurse -File) {
        $entry = $file.FullName.Substring($stage.Length + 1).Replace('\', '/')
        [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $file.FullName, $entry, 'Optimal')
    }
} finally { $zip.Dispose() }
Remove-Item $stage -Recurse -Force
$hash = (Get-FileHash $archive -Algorithm SHA256).Hash.ToLower()
[IO.File]::WriteAllText((Join-Path $dist 'SHA256SUMS.txt'), "$hash  $(Split-Path $archive -Leaf)`n")
Write-Output "$archive`n$hash"
