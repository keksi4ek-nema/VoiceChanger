#Requires -Version 5.1
<#
  Отдельный стабильный скрипт упаковки Windows-релиза для GitHub Actions.
  Собирает только установщик приложения (ZIP + Inno Setup EXE, если доступен) и SHA256SUMS.txt.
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
$Root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $Root

Write-Host "=== GitHub Release Build: VoIceChange Manager v$Version (Windows x64) ===" -ForegroundColor Cyan

if (-not $SkipBuild) {
    Write-Host "[1/4] Building vc-ui (--release --locked)..." -ForegroundColor Yellow
    cargo build --release --locked -p vc-ui
    if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p vc-ui failed ($LASTEXITCODE)" }
}

$DistDir   = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $Root $OutDir }
$Staging   = Join-Path $DistDir "staging"
$InstFiles = Join-Path $Staging "installer_files"
$InstIcons = Join-Path $InstFiles "icons"
$AppStage  = Join-Path $InstFiles "app"

if (Test-Path $Staging) { Remove-Item -Path $Staging -Recurse -Force }
New-Item -ItemType Directory -Force -Path $AppStage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $AppStage "models\base") | Out-Null
New-Item -ItemType Directory -Force -Path $InstIcons | Out-Null

Write-Host "[2/4] Staging application files, ORT DLLs, catalog and GUI launchers..." -ForegroundColor Yellow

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

$WinInstDir = Join-Path $Root "installer\windows"
foreach ($ico in @("app.ico", "installer.ico", "uninstall.ico")) {
    $srcIco = Join-Path $WinInstDir "icons\$ico"
    if (Test-Path $srcIco) { Copy-Item $srcIco (Join-Path $InstIcons $ico) -Force }
}
foreach ($f in @("Install-VoIceChange.ps1", "Uninstall-VoIceChange.ps1", "LICENSE_RU.txt", "INSTALL_STEPS_RU.txt")) {
    $src = Join-Path $WinInstDir $f
    if (-not (Test-Path $src)) { throw "Missing installer asset: $src" }
    Copy-Item $src (Join-Path $InstFiles $f) -Force
}

# Компилируем нативные WinExe-лаунчеры без консоли
$CscExe = @(
    "C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
    "C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $CscExe) { throw "C# compiler (csc.exe) not found on this Windows runner." }

$instExeOut   = Join-Path $Staging "VoIceChange-Installer.exe"
$uninstExeOut = Join-Path $InstFiles "Uninstall.exe"

$args1 = @("/nologo", "/target:winexe", "/optimize+", "/r:System.Windows.Forms.dll", "/out:$instExeOut")
if (Test-Path (Join-Path $InstIcons "installer.ico")) { $args1 += "/win32icon:$(Join-Path $InstIcons 'installer.ico')" }
$args1 += (Join-Path $WinInstDir "InstallLauncher.cs")
& $CscExe @args1
if ($LASTEXITCODE -ne 0) { throw "Failed to compile VoIceChange-Installer.exe" }

$args2 = @("/nologo", "/target:winexe", "/optimize+", "/r:System.Windows.Forms.dll", "/out:$uninstExeOut")
if (Test-Path (Join-Path $InstIcons "uninstall.ico")) { $args2 += "/win32icon:$(Join-Path $InstIcons 'uninstall.ico')" }
$args2 += (Join-Path $WinInstDir "UninstallLauncher.cs")
& $CscExe @args2
if ($LASTEXITCODE -ne 0) { throw "Failed to compile Uninstall.exe" }

Write-Host "[3/4] Packaging VoIceChange-v$Version-win64-installer.zip..." -ForegroundColor Yellow
$MainZip = Join-Path $DistDir "VoIceChange-v$Version-win64-installer.zip"
if (Test-Path $MainZip) { Remove-Item $MainZip -Force }
Compress-Archive -Path (Join-Path $Staging "*") -DestinationPath $MainZip -CompressionLevel Optimal

$Artifacts = @($MainZip)

Write-Host "[4/4] Checking Inno Setup 6 (ISCC.exe)..." -ForegroundColor Yellow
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
        Write-Host "  ISCC.exe not found — skipping .exe setup (ZIP installer is ready)." -ForegroundColor DarkGray
    }
}

# Генерируем SHA256SUMS.txt для собранных файлов
$SumFile = Join-Path $DistDir "SHA256SUMS.txt"
$SumLines = foreach ($a in $Artifacts) {
    $h = (Get-FileHash -Path $a -Algorithm SHA256).Hash.ToLower()
    "$h  $(Split-Path -Leaf $a)"
}
[System.IO.File]::WriteAllLines($SumFile, $SumLines, (New-Object System.Text.UTF8Encoding($false)))

Write-Host "`n=== Release build complete ===" -ForegroundColor Green
foreach ($line in $SumLines) { Write-Host "  $line" }