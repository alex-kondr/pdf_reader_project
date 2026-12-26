# Збирає реліз у dist/: інсталятор PDF-Maisternia-Setup.exe, архів pdf_workstation-vX.Y.Z-windows-x64.zip
# (портативна версія, з нього ж оновлюються встановлені копії) і SHA256SUMS.txt.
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
# Середовище Visual C++ поруч із програмою: на чистому Windows його може не бути.
$redist = Get-ChildItem "${env:ProgramFiles(x86)}\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC14*.CRT",
    "$env:ProgramFiles\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC14*.CRT" -Directory -ErrorAction SilentlyContinue |
    Sort-Object { [version]($_.Parent.Parent.Name) } | Select-Object -Last 1
if (-not $redist) { throw 'Немає файлів VC\Redist: встановіть «C++ Build Tools»' }
# msvcp140_1.dll потрібна модулю пошуку за змістом.
foreach ($name in 'msvcp140.dll', 'msvcp140_1.dll', 'vcruntime140.dll', 'vcruntime140_1.dll') { Copy-Item (Join-Path $redist.FullName $name) $stage }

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

# Компілятор Inno Setup - із закріпленого пакета NuGet, нічого не встановлюючи.
$innoVersion = '7.1.1'
$innoHash = '116cc1548c861f2f9bb9aef9b3017ed834e49804b6435853a8b6ba2e8f76ba67'
$inno = Join-Path $metadata.target_directory "inno-$innoVersion"
if (-not (Test-Path "$inno\tools\ISCC.exe")) {
    $package = "$inno.zip"
    [Net.ServicePointManager]::SecurityProtocol = 'Tls12'
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest "https://api.nuget.org/v3-flatcontainer/tools.innosetup/$innoVersion/tools.innosetup.$innoVersion.nupkg" -OutFile $package -UseBasicParsing
    if ((Get-FileHash $package -Algorithm SHA256).Hash -ne $innoHash) { throw 'Inno Setup: контрольна сума не збігається' }
    [IO.Compression.ZipFile]::ExtractToDirectory($package, $inno)
    Remove-Item $package
}
# Адреси модулів записано один раз - у коді програми.
function Read-Constant($file, $name) {
    $text = [IO.File]::ReadAllText("$root\src\$file")
    if ($text -notmatch "const ${name}: &str = `"([^`"]+)`"") { throw "$file`: немає $name" }
    $Matches[1]
}
& "$inno\tools\ISCC.exe" /Qp "/DVersion=$version" "/DStage=$stage" "/DOutput=$dist" `
    "/DNaps2Version=$(Read-Constant 'scanner\naps2.rs' 'VERSION')" "/DNaps2Url=$(Read-Constant 'scanner\naps2.rs' 'URL')" `
    "/DRuntimeUrl=$(Read-Constant 'context\mod.rs' 'RUNTIME_URL')" "/DRuntimeHash=$(Read-Constant 'context\mod.rs' 'RUNTIME_SHA256')" `
    "/DModelUrl=$(Read-Constant 'context\mod.rs' 'MODEL_URL')" "/DModelHash=$(Read-Constant 'context\mod.rs' 'MODEL_SHA256')" `
    "/DVocabularyUrl=$(Read-Constant 'context\mod.rs' 'VOCABULARY_URL')" "/DVocabularyHash=$(Read-Constant 'context\mod.rs' 'VOCABULARY_SHA256')" `
    "/DNaps2Hash=$(Read-Constant 'scanner\naps2.rs' 'SHA256')" "/DKepUrl=$(Read-Constant 'modules.rs' 'KEP_URL')" "$root\scripts\setup.iss"
if ($LASTEXITCODE) { throw 'Inno Setup: помилка' }
Remove-Item $stage -Recurse -Force

$setup = Join-Path $dist 'PDF-Maisternia-Setup.exe'
$sums = foreach ($file in $archive, $setup) { "$((Get-FileHash $file -Algorithm SHA256).Hash.ToLower())  $(Split-Path $file -Leaf)" }
[IO.File]::WriteAllText((Join-Path $dist 'SHA256SUMS.txt'), ($sums -join "`n") + "`n")
$sums
