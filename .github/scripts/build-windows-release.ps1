#Requires -Version 5.1
<#
  Стабильный скрипт упаковки Windows-релиза для GitHub Actions и локальной сборки.
  Собирает:
    1) VoIceChange-v<Version>-win64-portable.zip (чистая portable-версия с portable.txt)
    2) VoIceChange-Setup-<Version>-win64.exe (единый установщик Inno Setup 6)
    3) SHA256SUMS.txt
  Архивы дополнений (rvc-converter-addon-v1.zip, voice-*.zip) НЕ пересобираются,
  чтобы не нарушать строгую проверку SHA-256 в catalog/voices_catalog.json.
#>
param(
    [string]$Version = "1.1.0",
    [string]$OutDir = "dist",
    [switch]$SkipBuild,
    [switch]$SkipInno
)

$ErrorActionPreference = 'Stop'
$Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
$Root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $Root

Write-Host "=== Windows Release Build: VoIceChange Manager v$Version (Windows x64) ===" -ForegroundColor Cyan

if (-not $SkipBuild) {
    Write-Host "[1/4] Building vc-ui (--release --locked)..." -ForegroundColor Yellow
    cargo build --release --locked -p vc-ui
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p vc-ui failed ($LASTEXITCODE)" }
}

$DistDir    = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $Root $OutDir }
$Staging    = Join-Path $DistDir "staging"
$InstFiles  = Join-Path $Staging "installer_files"
$AppStage   = Join-Path $InstFiles "app"
$PortStage  = Join-Path $Staging "portable"

if (Test-Path $Staging) { Remove-Item -Path $Staging -Recurse -Force }
New-Item -ItemType Directory -Force -Path $AppStage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $AppStage "models\base") | Out-Null

Write-Host "[2/4] Staging application files, ORT DLLs, catalog and converter scripts..." -ForegroundColor Yellow

$ExeSrc = Join-Path $Root "target\release\vc-ui.exe"
if (-not (Test-Path $ExeSrc)) { throw "Missing compiled binary: $ExeSrc" }
Copy-Item $ExeSrc (Join-Path $AppStage "vc-ui.exe") -Force

# Обязательные DLL для ONNX Runtime + DirectML
foreach ($dll in @("onnxruntime.dll", "DirectML.dll")) {
    $src = @(
        (Join-Path $Root "libs\ort\$dll"),
        (Join-Path $Root "target\release\$dll")
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $src) {
        throw "Required runtime DLL not found: $dll (expected in libs\ort\)"
    }
    Copy-Item $src (Join-Path $AppStage $dll) -Force
}

$OptShared = Join-Path $Root "libs\ort\onnxruntime_providers_shared.dll"
if (Test-Path $OptShared) {
    Copy-Item $OptShared (Join-Path $AppStage "onnxruntime_providers_shared.dll") -Force
}

foreach ($doc in @("LICENSE", "TERMS_OF_USE.md", "THIRD_PARTY_NOTICES.md", "README.md")) {
    $docSrc = Join-Path $Root $doc
    if (-not (Test-Path $docSrc)) { throw "Missing required document: $doc" }
    Copy-Item $docSrc (Join-Path $AppStage $doc) -Force
}

$CatSrc = Join-Path $Root "catalog\voices_catalog.json"
if (-not (Test-Path $CatSrc)) { throw "Missing catalog: $CatSrc" }
$CatStage = Join-Path $AppStage "catalog"
New-Item -ItemType Directory -Force -Path $CatStage | Out-Null
Copy-Item $CatSrc (Join-Path $CatStage "voices_catalog.json") -Force

$ConvDir = Join-Path $Root "tools\rvc-converter"
if (Test-Path (Join-Path $ConvDir "convert.py")) {
    $ConvStage = Join-Path $AppStage "tools\rvc-converter"
    New-Item -ItemType Directory -Force -Path $ConvStage | Out-Null
    Get-ChildItem -Path $ConvDir -File |
        Where-Object { $_.Extension -in @(".py", ".txt", ".md") } |
        ForEach-Object { Copy-Item $_.FullName (Join-Path $ConvStage $_.Name) -Force }
}

Write-Host "[3/4] Packaging VoIceChange-v$Version-win64-portable.zip..." -ForegroundColor Yellow
Copy-Item -Path $AppStage -Destination $PortStage -Recurse -Force
[System.IO.File]::WriteAllText(
    (Join-Path $PortStage "portable.txt"),
    "Portable mode marker: settings and models are stored next to vc-ui.exe.`n",
    $Utf8NoBom
)

$PortableZip = Join-Path $DistDir "VoIceChange-v$Version-win64-portable.zip"
if (Test-Path $PortableZip) { Remove-Item $PortableZip -Force }
Compress-Archive -Path (Join-Path $PortStage "*") -DestinationPath $PortableZip -CompressionLevel Optimal

$Artifacts = @($PortableZip)

Write-Host "[4/4] Building Inno Setup 6 installer (ISCC.exe)..." -ForegroundColor Yellow
$WinInstDir = Join-Path $Root "installer\windows"
if (-not $SkipInno) {
    $Iscc = @(
        "C:\Program Files (x86)\Inno Setup 6\ISCC.exe",
        "C:\Program Files\Inno Setup 6\ISCC.exe"
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1

    if ($Iscc) {
        $IssFile = Join-Path $WinInstDir "VoIceChange-Setup.iss"
        & $Iscc "/DMyAppVersion=$Version" "/O$DistDir" $IssFile
        if ($LASTEXITCODE -ne 0) { throw "ISCC.exe failed ($LASTEXITCODE)" }
        $SetupExe = Join-Path $DistDir "VoIceChange-Setup-$Version-win64.exe"
        if (Test-Path $SetupExe) {
            $Artifacts += $SetupExe
            Write-Host "  Built Inno Setup installer: $SetupExe" -ForegroundColor Green
        }
    } else {
        Write-Host "  ISCC.exe not found - skipping .exe setup (portable ZIP is ready)." -ForegroundColor DarkGray
    }
}

# Генерируем SHA256SUMS.txt для собранных файлов
$SumFile = Join-Path $DistDir "SHA256SUMS.txt"
$SumLines = foreach ($a in $Artifacts) {
    $h = (Get-FileHash -Path $a -Algorithm SHA256).Hash.ToLower()
    "$h  $(Split-Path -Leaf $a)"
}
[System.IO.File]::WriteAllLines($SumFile, $SumLines, $Utf8NoBom)

Write-Host "`n=== Release build complete ===" -ForegroundColor Green
foreach ($line in $SumLines) { Write-Host "  $line" }