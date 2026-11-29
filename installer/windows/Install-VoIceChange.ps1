#Requires -Version 5.1
<#
  VoIceChange Manager — Установщик для Windows 10/11 (x64)
  Если программа уже установлена -> Шаг 1: Удаление предыдущей версии (как в деинсталляторе).
  Далее: Приветствие -> Лицензия -> Параметры -> Установка (с откатом при отмене) -> Настройка микрофона -> Готово.
#>
[CmdletBinding()]
param(
    [string]$SourceDir = ""
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
[System.Windows.Forms.Application]::SetUnhandledExceptionMode([System.Windows.Forms.UnhandledExceptionMode]::CatchException)
[System.Windows.Forms.Application]::add_ThreadException({
    param($s, $e)
    $exMsg = if ($e -and $e.Exception) { $e.Exception.Message } else { "Неизвестная ошибка" }
    [System.Windows.Forms.MessageBox]::Show(
        "Не удалось выполнить действие:`r`n`r`n$exMsg",
        "VoIceChange Manager",
        [System.Windows.Forms.MessageBoxButtons]::OK,
        [System.Windows.Forms.MessageBoxIcon]::Warning
    ) | Out-Null
})

# Отдельный AppUserModelID, чтобы Windows показывала нашу иконку установки на панели задач, а не значок PowerShell
if (-not ([System.Management.Automation.PSTypeName]'VcShellAppId').Type) {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class VcShellAppId {
    [DllImport("shell32.dll", CharSet = CharSet.Unicode)]
    public static extern int SetCurrentProcessExplicitAppUserModelID(string AppID);
}
"@ -Language CSharp
}
try { [VcShellAppId]::SetCurrentProcessExplicitAppUserModelID("VoIceChange.Installer.1.0") | Out-Null } catch {}

# Встроенный нативный рекордер PCM16 48kHz Mono WAV через Windows winmm.dll (для настройки микрофона — 5 фраз)
if (-not ([System.Management.Automation.PSTypeName]'VcMciRecorder').Type) {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class VcMciRecorder {
    [DllImport("winmm.dll", CharSet = CharSet.Unicode)]
    private static extern int mciSendStringW(string command, StringBuilder buffer, int bufferSize, IntPtr hwndCallback);

    public static int Send(string cmd) {
        return mciSendStringW(cmd, null, 0, IntPtr.Zero);
    }

    public static bool StartRecording() {
        Send("close vcrec");
        if (Send("open new type waveaudio alias vcrec") != 0) return false;
        Send("set vcrec time format ms bitspersample 16 channels 1 samplespersec 48000 alignment 2 bytespersec 96000");
        return Send("record vcrec") == 0;
    }

    public static bool StopAndSave(string wavPath) {
        Send("stop vcrec");
        int rc = Send("save vcrec \"" + wavPath + "\"");
        Send("close vcrec");
        return rc == 0;
    }

    public static void Abort() {
        Send("stop vcrec");
        Send("close vcrec");
    }
}
"@ -Language CSharp
}

$AppName      = "VoIceChange Manager"
$AppVersion   = "1.1.0"
$Publisher    = "keksi4ek-nema"
$RepoUrl      = "https://github.com/keksi4ek-nema/VoiceChanger"
$ConvZipUrl   = "https://github.com/keksi4ek-nema/VoiceChanger/releases/download/v1.0.0/rvc-converter-addon-v1.zip"
$UninstRegKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\VoIceChange"
$DocsDir      = [Environment]::GetFolderPath("MyDocuments")

$ScriptRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
if ([string]::IsNullOrWhiteSpace($SourceDir)) {
    if (Test-Path (Join-Path $ScriptRoot "app\vc-ui.exe")) {
        $SourceDir = Join-Path $ScriptRoot "app"
    } elseif (Test-Path (Join-Path $ScriptRoot "vc-ui.exe")) {
        $SourceDir = $ScriptRoot
    } elseif ($ScriptRoot -and (Split-Path -Parent $ScriptRoot) -and (Test-Path (Join-Path (Split-Path -Parent (Split-Path -Parent $ScriptRoot)) "target\release\vc-ui.exe"))) {
        $SourceDir = Split-Path -Parent (Split-Path -Parent $ScriptRoot)
    } else {
        $SourceDir = $ScriptRoot
    }
}

# Проверяем, установлена ли уже предыдущая версия VoIceChange
$DefaultInstallDir = Join-Path $env:LOCALAPPDATA "Programs\VoIceChange"
$ExistingInstallDir = ""
$ExistingVersion = ""
if (Test-Path $UninstRegKey) {
    try {
        $p = Get-ItemProperty -Path $UninstRegKey -ErrorAction SilentlyContinue
        if ($p -and $p.InstallLocation -and (Test-Path (Join-Path $p.InstallLocation "vc-ui.exe"))) {
            $ExistingInstallDir = [string]$p.InstallLocation
            $ExistingVersion = if ($p.DisplayVersion) { [string]$p.DisplayVersion } else { "" }
        }
    } catch {}
}
if ([string]::IsNullOrWhiteSpace($ExistingInstallDir) -and (Test-Path (Join-Path $DefaultInstallDir "vc-ui.exe"))) {
    $ExistingInstallDir = $DefaultInstallDir
}
$IsUpgradeMode = -not [string]::IsNullOrWhiteSpace($ExistingInstallDir)
$TotalSteps = if ($IsUpgradeMode) { 7 } else { 6 }

# Палитра тёмной темы VoIceChange
$ColBg          = [System.Drawing.Color]::FromArgb(15, 20, 30)
$ColCard        = [System.Drawing.Color]::FromArgb(24, 31, 46)
$ColInput       = [System.Drawing.Color]::FromArgb(18, 24, 36)
$ColBorder      = [System.Drawing.Color]::FromArgb(52, 66, 92)
$ColAccent      = [System.Drawing.Color]::FromArgb(56, 189, 248)
$ColOk          = [System.Drawing.Color]::FromArgb(74, 222, 128)
$ColWarn        = [System.Drawing.Color]::FromArgb(251, 191, 36)
$ColErr         = [System.Drawing.Color]::FromArgb(248, 113, 113)
$ColText        = [System.Drawing.Color]::FromArgb(241, 245, 249)
$ColMuted       = [System.Drawing.Color]::FromArgb(148, 163, 184)
$ColBtnDark     = [System.Drawing.Color]::FromArgb(35, 45, 66)
$ColBtnDisBg    = [System.Drawing.Color]::FromArgb(42, 50, 66)
$ColBtnDisFg    = [System.Drawing.Color]::FromArgb(115, 128, 150)
$ColBtnDisBdr   = [System.Drawing.Color]::FromArgb(58, 68, 88)

$FontTitle  = New-Object System.Drawing.Font("Segoe UI", 15, [System.Drawing.FontStyle]::Bold)
$FontSub    = New-Object System.Drawing.Font("Segoe UI", 10, [System.Drawing.FontStyle]::Bold)
$FontBody   = New-Object System.Drawing.Font("Segoe UI", 9.5)
$FontSmall  = New-Object System.Drawing.Font("Segoe UI", 8.5)
$FontMono   = New-Object System.Drawing.Font("Consolas", 8.5)

$Form = New-Object System.Windows.Forms.Form
$Form.Text = "Установка $AppName $AppVersion"
$Form.AutoScaleMode = [System.Windows.Forms.AutoScaleMode]::None
$Form.ClientSize = New-Object System.Drawing.Size(740, 560)
$Form.StartPosition = "CenterScreen"
$Form.FormBorderStyle = "FixedDialog"
$Form.MaximizeBox = $false
$Form.ShowInTaskbar = $true
$Form.BackColor = $ColBg
$Form.ForeColor = $ColText

# Иконка окна и панели задач (тема установки, без значка PowerShell!)
$InstallerIcoObj = $null
foreach ($icoCand in @(
    (Join-Path $ScriptRoot "icons\installer.ico"),
    (Join-Path $ScriptRoot "installer.ico")
)) {
    if (Test-Path $icoCand) {
        try { $InstallerIcoObj = New-Object System.Drawing.Icon($icoCand); break } catch {}
    }
}
$UninstallIcoObj = $null
foreach ($icoCand in @(
    (Join-Path $ScriptRoot "icons\uninstall.ico"),
    (Join-Path $ScriptRoot "uninstall.ico")
)) {
    if (Test-Path $icoCand) {
        try { $UninstallIcoObj = New-Object System.Drawing.Icon($icoCand); break } catch {}
    }
}
if ($InstallerIcoObj) { $Form.Icon = $InstallerIcoObj }
$Form.Add_Shown({ $Form.TopMost = $true; $Form.Activate(); $Form.TopMost = $false })

# --- Верхняя шапка (740 x 82) ---
$Header = New-Object System.Windows.Forms.Panel
$Header.Dock = "Top"
$Header.Height = 82
$Header.BackColor = $ColCard
$Form.Controls.Add($Header)

$AccentBar = New-Object System.Windows.Forms.Panel
$AccentBar.Dock = "Bottom"
$AccentBar.Height = 2
$AccentBar.BackColor = $ColAccent
$Header.Controls.Add($AccentBar)

$LblStepTitle = New-Object System.Windows.Forms.Label
$LblStepTitle.Location = New-Object System.Drawing.Point(24, 14)
$LblStepTitle.Size = New-Object System.Drawing.Size(570, 30)
$LblStepTitle.Font = $FontTitle
$LblStepTitle.ForeColor = $ColText
$Header.Controls.Add($LblStepTitle)

$LblStepSub = New-Object System.Windows.Forms.Label
$LblStepSub.Location = New-Object System.Drawing.Point(26, 48)
$LblStepSub.Size = New-Object System.Drawing.Size(570, 24)
$LblStepSub.Font = $FontBody
$LblStepSub.ForeColor = $ColMuted
$Header.Controls.Add($LblStepSub)

$LblStepNum = New-Object System.Windows.Forms.Label
$LblStepNum.Location = New-Object System.Drawing.Point(604, 24)
$LblStepNum.Size = New-Object System.Drawing.Size(112, 28)
$LblStepNum.Font = $FontSub
$LblStepNum.ForeColor = $ColAccent
$LblStepNum.TextAlign = "MiddleRight"
$Header.Controls.Add($LblStepNum)

# --- Нижняя панель кнопок (740 x 66) ---
$Footer = New-Object System.Windows.Forms.Panel
$Footer.Dock = "Bottom"
$Footer.Height = 66
$Footer.BackColor = $ColCard
$Form.Controls.Add($Footer)

$FooterBorder = New-Object System.Windows.Forms.Panel
$FooterBorder.Dock = "Top"
$FooterBorder.Height = 1
$FooterBorder.BackColor = $ColBorder
$Footer.Controls.Add($FooterBorder)

function Set-ButtonVisual([System.Windows.Forms.Button]$Btn, [bool]$IsEnabled, [bool]$IsPrimary, [bool]$IsDanger = $false) {
    $Btn.Enabled = $IsEnabled
    if (-not $IsEnabled) {
        $Btn.BackColor = $ColBtnDisBg
        $Btn.ForeColor = $ColBtnDisFg
        $Btn.FlatAppearance.BorderColor = $ColBtnDisBdr
        $Btn.Cursor = "Default"
    } elseif ($IsDanger) {
        $Btn.BackColor = $ColErr
        $Btn.ForeColor = [System.Drawing.Color]::FromArgb(15, 18, 24)
        $Btn.FlatAppearance.BorderColor = $ColErr
        $Btn.Cursor = "Hand"
    } elseif ($IsPrimary) {
        $Btn.BackColor = $ColAccent
        $Btn.ForeColor = [System.Drawing.Color]::FromArgb(10, 18, 28)
        $Btn.FlatAppearance.BorderColor = $ColAccent
        $Btn.Cursor = "Hand"
    } else {
        $Btn.BackColor = $ColBtnDark
        $Btn.ForeColor = $ColText
        $Btn.FlatAppearance.BorderColor = $ColBorder
        $Btn.Cursor = "Hand"
    }
}

function New-FlatButton([string]$Text, [int]$X, [int]$W, [bool]$Primary) {
    $b = New-Object System.Windows.Forms.Button
    $b.Text = $Text
    $b.Location = New-Object System.Drawing.Point($X, 15)
    $b.Size = New-Object System.Drawing.Size($W, 36)
    $b.FlatStyle = "Flat"
    $b.FlatAppearance.BorderSize = 1
    $b.Font = $FontSub
    Set-ButtonVisual $b $true $Primary
    return $b
}

$BtnCancel = New-FlatButton "Отмена" 24 110 $false
$BtnBack   = New-FlatButton "< Назад" 446 116 $false
$BtnNext   = New-FlatButton "Далее >" 574 142 $true
$Footer.Controls.AddRange(@($BtnCancel, $BtnBack, $BtnNext))

# --- Контейнер страниц (740 x 412 px) ---
$BodyPanel = New-Object System.Windows.Forms.Panel
$BodyPanel.Dock = "Fill"
$BodyPanel.BackColor = $ColBg
$Form.Controls.Add($BodyPanel)
$BodyPanel.BringToFront()

function New-PagePanel() {
    $p = New-Object System.Windows.Forms.Panel
    $p.Dock = "Fill"
    $p.BackColor = $ColBg
    $p.Visible = $false
    $BodyPanel.Controls.Add($p)
    return $p
}

# ==================== ШАГ 0 (ЕСЛИ УЖЕ УСТАНОВЛЕНО): УДАЛЕНИЕ СТАРОЙ ВЕРСИИ ====================
$Page0 = New-PagePanel

$P0Card = New-Object System.Windows.Forms.Panel
$P0Card.Location = New-Object System.Drawing.Point(24, 16)
$P0Card.Size = New-Object System.Drawing.Size(692, 206)
$P0Card.BackColor = $ColCard
$Page0.Controls.Add($P0Card)

$LblP0KeepHdr = New-Object System.Windows.Forms.Label
$LblP0KeepHdr.Location = New-Object System.Drawing.Point(16, 14)
$LblP0KeepHdr.Size = New-Object System.Drawing.Size(660, 24)
$LblP0KeepHdr.Font = $FontSub
$LblP0KeepHdr.ForeColor = $ColText
$LblP0KeepHdr.Text = "Сохранить перед удалением старой версии (резервная копия в папке «Документы»):"
$P0Card.Controls.Add($LblP0KeepHdr)

$ChkUpgKeepTests = New-Object System.Windows.Forms.CheckBox
$ChkUpgKeepTests.Location = New-Object System.Drawing.Point(18, 46)
$ChkUpgKeepTests.Size = New-Object System.Drawing.Size(656, 26)
$ChkUpgKeepTests.Font = $FontBody
$ChkUpgKeepTests.Checked = $true
$ChkUpgKeepTests.Text = "Сохранить записанные тестовые образцы голоса"
$P0Card.Controls.Add($ChkUpgKeepTests)

$ChkUpgKeepVoices = New-Object System.Windows.Forms.CheckBox
$ChkUpgKeepVoices.Location = New-Object System.Drawing.Point(18, 78)
$ChkUpgKeepVoices.Size = New-Object System.Drawing.Size(656, 26)
$ChkUpgKeepVoices.Font = $FontBody
$ChkUpgKeepVoices.Checked = $true
$ChkUpgKeepVoices.Text = "Сохранить скачанные и добавленные голоса"
$P0Card.Controls.Add($ChkUpgKeepVoices)

$ChkUpgKeepSettings = New-Object System.Windows.Forms.CheckBox
$ChkUpgKeepSettings.Location = New-Object System.Drawing.Point(18, 110)
$ChkUpgKeepSettings.Size = New-Object System.Drawing.Size(656, 26)
$ChkUpgKeepSettings.Font = $FontBody
$ChkUpgKeepSettings.Checked = $false
$ChkUpgKeepSettings.Text = "Сохранить настройки программы и горячие клавиши"
$P0Card.Controls.Add($ChkUpgKeepSettings)

$ChkUpgKeepBase = New-Object System.Windows.Forms.CheckBox
$ChkUpgKeepBase.Location = New-Object System.Drawing.Point(18, 142)
$ChkUpgKeepBase.Size = New-Object System.Drawing.Size(656, 26)
$ChkUpgKeepBase.Font = $FontBody
$ChkUpgKeepBase.Checked = $false
$ChkUpgKeepBase.Text = "Сохранить движок реалистичных голосов (~530 МБ)"
$P0Card.Controls.Add($ChkUpgKeepBase)

$BtnP0ClearAll = New-Object System.Windows.Forms.LinkLabel
$BtnP0ClearAll.Location = New-Object System.Drawing.Point(18, 174)
$BtnP0ClearAll.Size = New-Object System.Drawing.Size(360, 22)
$BtnP0ClearAll.Font = $FontSmall
$BtnP0ClearAll.LinkColor = $ColErr
$BtnP0ClearAll.Text = "Снять все галочки (удалить все файлы полностью)"
$BtnP0ClearAll.Add_LinkClicked({
    $ChkUpgKeepTests.Checked = $false
    $ChkUpgKeepVoices.Checked = $false
    $ChkUpgKeepSettings.Checked = $false
    $ChkUpgKeepBase.Checked = $false
})
$P0Card.Controls.Add($BtnP0ClearAll)

$ChkUpgRestoreToNew = New-Object System.Windows.Forms.CheckBox
$ChkUpgRestoreToNew.Location = New-Object System.Drawing.Point(24, 234)
$ChkUpgRestoreToNew.Size = New-Object System.Drawing.Size(692, 26)
$ChkUpgRestoreToNew.Font = $FontSub
$ChkUpgRestoreToNew.ForeColor = $ColAccent
$ChkUpgRestoreToNew.Checked = $true
$ChkUpgRestoreToNew.Text = "Автоматически перенести выбранные данные в новую версию"
$Page0.Controls.Add($ChkUpgRestoreToNew)

function Sync-UpgradeRestoreCheckbox() {
    $any = $ChkUpgKeepTests.Checked -or $ChkUpgKeepVoices.Checked -or $ChkUpgKeepSettings.Checked -or $ChkUpgKeepBase.Checked
    $ChkUpgRestoreToNew.Enabled = $any
    if (-not $any) { $ChkUpgRestoreToNew.Checked = $false }
}
$ChkUpgKeepTests.Add_CheckedChanged({ Sync-UpgradeRestoreCheckbox })
$ChkUpgKeepVoices.Add_CheckedChanged({ Sync-UpgradeRestoreCheckbox })
$ChkUpgKeepSettings.Add_CheckedChanged({ Sync-UpgradeRestoreCheckbox })
$ChkUpgKeepBase.Add_CheckedChanged({ Sync-UpgradeRestoreCheckbox })

$LblUpgStatus = New-Object System.Windows.Forms.Label
$LblUpgStatus.Location = New-Object System.Drawing.Point(24, 270)
$LblUpgStatus.Size = New-Object System.Drawing.Size(692, 22)
$LblUpgStatus.Font = $FontSmall
$LblUpgStatus.ForeColor = $ColText
$LblUpgStatus.Text = "Нажмите «Удалить и продолжить >», чтобы очистить старую версию и перейти к установке."
$Page0.Controls.Add($LblUpgStatus)

$ProgUpgBar = New-Object System.Windows.Forms.ProgressBar
$ProgUpgBar.Location = New-Object System.Drawing.Point(24, 296)
$ProgUpgBar.Size = New-Object System.Drawing.Size(692, 20)
$ProgUpgBar.Minimum = 0
$ProgUpgBar.Maximum = 100
$ProgUpgBar.Style = "Continuous"
$Page0.Controls.Add($ProgUpgBar)

$LblUpgPathNote = New-Object System.Windows.Forms.Label
$LblUpgPathNote.Location = New-Object System.Drawing.Point(24, 330)
$LblUpgPathNote.Size = New-Object System.Drawing.Size(692, 54)
$LblUpgPathNote.Font = $FontSmall
$LblUpgPathNote.ForeColor = $ColMuted
$LblUpgPathNote.Text = "Папка установленной версии: $ExistingInstallDir`r`nПосле удаления старой версии сразу откроется установка новой версии без лишних файлов."
$Page0.Controls.Add($LblUpgPathNote)

# ==================== ШАГ 1: ПРИВЕТСТВИЕ ====================
$Page1 = New-PagePanel

$P1Intro = New-Object System.Windows.Forms.Label
$P1Intro.Location = New-Object System.Drawing.Point(24, 18)
$P1Intro.Size = New-Object System.Drawing.Size(692, 74)
$P1Intro.Font = $FontBody
$P1Intro.ForeColor = $ColText
$P1Intro.Text = "Добро пожаловать в мастер установки $AppName $AppVersion!`r`n`r`nПрограмма меняет ваш голос в реальном времени и работает в любых играх, Discord, Telegram и других приложениях Windows."
$Page1.Controls.Add($P1Intro)

$P1Card = New-Object System.Windows.Forms.Panel
$P1Card.Location = New-Object System.Drawing.Point(24, 102)
$P1Card.Size = New-Object System.Drawing.Size(692, 280)
$P1Card.BackColor = $ColCard
$Page1.Controls.Add($P1Card)

$P1Steps = New-Object System.Windows.Forms.Label
$P1Steps.Location = New-Object System.Drawing.Point(20, 18)
$P1Steps.Size = New-Object System.Drawing.Size(652, 246)
$P1Steps.Font = $FontBody
$P1Steps.ForeColor = $ColText
$P1Steps.Text = @"
Что сделает этот установщик:

  1. Установит приложение в выбранную папку (права администратора не требуются).

  2. Настроит 5 встроенных голосов (Робот, Рация, Эхо, Шёпот, Пришелец).
     Дополнительные реалистичные голоса можно скачать во вкладке «Дополнения».

  3. Настроит защиту микрофона: при закрытии или сбое программы ваш обычный
     микрофон автоматически вернётся в Windows.

  4. Приложение работает полностью автономно: интернет не требуется, никакие данные
     не собираются.
"@
$P1Card.Controls.Add($P1Steps)

# ==================== ШАГ 2: ЛИЦЕНЗИОННОЕ СОГЛАШЕНИЕ ====================
$Page2 = New-PagePanel

$TxtLicense = New-Object System.Windows.Forms.TextBox
$TxtLicense.Location = New-Object System.Drawing.Point(24, 14)
$TxtLicense.Size = New-Object System.Drawing.Size(692, 320)
$TxtLicense.Multiline = $true
$TxtLicense.ReadOnly = $true
$TxtLicense.TabStop = $false
$TxtLicense.ScrollBars = "Vertical"
$TxtLicense.BackColor = $ColInput
$TxtLicense.ForeColor = $ColText
$TxtLicense.Font = $FontSmall
$TxtLicense.BorderStyle = "FixedSingle"

$LicFile = Join-Path $ScriptRoot "LICENSE_RU.txt"
if (Test-Path $LicFile) {
    $TxtLicense.Text = (Get-Content -Path $LicFile -Raw -Encoding UTF8)
} else {
    $TxtLicense.Text = "ЛИЦЕНЗИОННОЕ СОГЛАШЕНИЕ VOICECHANGE MANAGER (MIT, © 2026 keksi4ek-nema)`r`n`r`nПрограмма предоставляется «КАК ЕСТЬ» без каких-либо гарантий. Сторонний драйвер VB-Audio Virtual Cable (Donationware) не входит в установщик; официальный сайт: https://vb-audio.com/Cable/"
}
$Page2.Controls.Add($TxtLicense)

$ChkAccept = New-Object System.Windows.Forms.CheckBox
$ChkAccept.Location = New-Object System.Drawing.Point(24, 346)
$ChkAccept.Size = New-Object System.Drawing.Size(692, 36)
$ChkAccept.Font = $FontSub
$ChkAccept.ForeColor = $ColAccent
$ChkAccept.Text = "Я принимаю условия лицензионного соглашения"
$Page2.Controls.Add($ChkAccept)

# ==================== ШАГ 3: ПАПКА И ПАРАМЕТРЫ ====================
$Page3 = New-PagePanel

$LblDir = New-Object System.Windows.Forms.Label
$LblDir.Location = New-Object System.Drawing.Point(24, 16)
$LblDir.Size = New-Object System.Drawing.Size(692, 24)
$LblDir.Font = $FontSub
$LblDir.Text = "Папка установки:"
$Page3.Controls.Add($LblDir)

$TxtInstallDir = New-Object System.Windows.Forms.TextBox
$TxtInstallDir.Location = New-Object System.Drawing.Point(24, 44)
$TxtInstallDir.Size = New-Object System.Drawing.Size(570, 30)
$TxtInstallDir.BackColor = $ColInput
$TxtInstallDir.ForeColor = $ColText
$TxtInstallDir.Font = $FontBody
$TxtInstallDir.Text = if ($IsUpgradeMode) { $ExistingInstallDir } else { $DefaultInstallDir }
$Page3.Controls.Add($TxtInstallDir)

$BtnBrowse = New-FlatButton "Обзор..." 606 110 $false
$BtnBrowse.Location = New-Object System.Drawing.Point(606, 41)
$BtnBrowse.Size = New-Object System.Drawing.Size(110, 30)
$Page3.Controls.Add($BtnBrowse)

$BtnBrowse.Add_Click({
    try {
        $dlg = New-Object System.Windows.Forms.FolderBrowserDialog
        $dlg.Description = "Выберите папку для установки $AppName"
        $dlg.SelectedPath = $TxtInstallDir.Text
        if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
            $sel = $dlg.SelectedPath.TrimEnd("\")
            if (-not $sel.EndsWith("VoIceChange")) { $sel = Join-Path $sel "VoIceChange" }
            $TxtInstallDir.Text = $sel
        }
    } catch {}
})

$CompCard = New-Object System.Windows.Forms.Panel
$CompCard.Location = New-Object System.Drawing.Point(24, 92)
$CompCard.Size = New-Object System.Drawing.Size(692, 290)
$CompCard.BackColor = $ColCard
$Page3.Controls.Add($CompCard)

$LblComp = New-Object System.Windows.Forms.Label
$LblComp.Location = New-Object System.Drawing.Point(18, 16)
$LblComp.Size = New-Object System.Drawing.Size(656, 24)
$LblComp.Font = $FontSub
$LblComp.ForeColor = $ColText
$LblComp.Text = "Дополнительные параметры установки:"
$CompCard.Controls.Add($LblComp)

$optY = 52
$ChkDesktop = New-Object System.Windows.Forms.CheckBox
$ChkDesktop.Location = New-Object System.Drawing.Point(20, $optY)
$ChkDesktop.Size = New-Object System.Drawing.Size(652, 28)
$ChkDesktop.Font = $FontBody
$ChkDesktop.ForeColor = $ColText
$ChkDesktop.Checked = $true
$ChkDesktop.Text = "Создать ярлык на Рабочем столе"
$CompCard.Controls.Add($ChkDesktop)
$optY += 38

$ChkStartMenu = New-Object System.Windows.Forms.CheckBox
$ChkStartMenu.Location = New-Object System.Drawing.Point(20, $optY)
$ChkStartMenu.Size = New-Object System.Drawing.Size(652, 28)
$ChkStartMenu.Font = $FontBody
$ChkStartMenu.ForeColor = $ColText
$ChkStartMenu.Checked = $true
$ChkStartMenu.Text = "Создать ярлык в меню «Пуск»"
$CompCard.Controls.Add($ChkStartMenu)
$optY += 42

$HasBaseModelsInPkg = (Test-Path (Join-Path $SourceDir "models\base\vec-768-layer-12.onnx"))
$ChkBase = $null
if ($HasBaseModelsInPkg) {
    $ChkBase = New-Object System.Windows.Forms.CheckBox
    $ChkBase.Location = New-Object System.Drawing.Point(20, $optY)
    $ChkBase.Size = New-Object System.Drawing.Size(652, 30)
    $ChkBase.Font = $FontBody
    $ChkBase.ForeColor = $ColText
    $ChkBase.Checked = $true
    $ChkBase.Text = "Установить движок реалистичных голосов (~530 МБ)"
    $CompCard.Controls.Add($ChkBase)
    $optY += 40
}

$ChkInstallConverter = New-Object System.Windows.Forms.CheckBox
$ChkInstallConverter.Location = New-Object System.Drawing.Point(20, $optY)
$ChkInstallConverter.Size = New-Object System.Drawing.Size(652, 48)
$ChkInstallConverter.Font = $FontBody
$ChkInstallConverter.ForeColor = $ColText
$ChkInstallConverter.Checked = $false
$ChkInstallConverter.Text = "Установить дополнение «Конвертер готовых моделей голосов» (по желанию)`r`nДля обученных нейросетей голоса (.pth; обычные MP3/WAV не подходят; ~2.5 ГБ, Python 3)"
$CompCard.Controls.Add($ChkInstallConverter)

$LblNoteP3 = New-Object System.Windows.Forms.Label
$LblNoteP3.Location = New-Object System.Drawing.Point(20, 238)
$LblNoteP3.Size = New-Object System.Drawing.Size(652, 38)
$LblNoteP3.Font = $FontSmall
$LblNoteP3.ForeColor = $ColMuted
$LblNoteP3.Text = "5 встроенных голосов (Робот, Рация, Эхо, Шёпот, Пришелец) устанавливаются автоматически."
$CompCard.Controls.Add($LblNoteP3)

# ==================== ШАГ 4: ХОД УСТАНОВКИ / ОТКАТА ====================
$Page4 = New-PagePanel

$LblProgress = New-Object System.Windows.Forms.Label
$LblProgress.Location = New-Object System.Drawing.Point(24, 16)
$LblProgress.Size = New-Object System.Drawing.Size(692, 26)
$LblProgress.Font = $FontSub
$LblProgress.ForeColor = $ColAccent
$LblProgress.Text = "Подготовка к установке..."
$Page4.Controls.Add($LblProgress)

$ProgBar = New-Object System.Windows.Forms.ProgressBar
$ProgBar.Location = New-Object System.Drawing.Point(24, 48)
$ProgBar.Size = New-Object System.Drawing.Size(692, 24)
$ProgBar.Minimum = 0
$ProgBar.Maximum = 100
$ProgBar.Style = "Continuous"
$Page4.Controls.Add($ProgBar)

$TxtLog = New-Object System.Windows.Forms.TextBox
$TxtLog.Location = New-Object System.Drawing.Point(24, 86)
$TxtLog.Size = New-Object System.Drawing.Size(692, 296)
$TxtLog.Multiline = $true
$TxtLog.ReadOnly = $true
$TxtLog.TabStop = $false
$TxtLog.ScrollBars = "Vertical"
$TxtLog.BackColor = $ColInput
$TxtLog.ForeColor = $ColText
$TxtLog.Font = $FontMono
$TxtLog.BorderStyle = "FixedSingle"
$Page4.Controls.Add($TxtLog)

# ==================== ШАГ 5: НАСТРОЙКА МИКРОФОНА (5 ФРАЗ, ПО ЖЕЛАНИЮ) ====================
$Page5 = New-PagePanel

$P5Intro = New-Object System.Windows.Forms.Label
$P5Intro.Location = New-Object System.Drawing.Point(24, 12)
$P5Intro.Size = New-Object System.Drawing.Size(692, 44)
$P5Intro.Font = $FontBody
$P5Intro.ForeColor = $ColText
$P5Intro.Text = "По желанию запишите до 5 коротких фраз (3–10 сек) — программа автоматически настроит шумоподавление под ваш микрофон и сохранит записи для подбора голосов. Этот шаг можно пропустить."
$Page5.Controls.Add($P5Intro)

$PhraseTemplates = @(
    @{ Id = "take_setup_1"; Title = "1. Спокойная речь";  Prompt = "«Привет, это обычная проверка моего микрофона.»" },
    @{ Id = "take_setup_2"; Title = "2. Быстрая речь";    Prompt = "«Быстрая фраза: идём вперёд, прикрываю слева!»" },
    @{ Id = "take_setup_3"; Title = "3. Громкий голос";   Prompt = "«Отличный момент, мы сделали это, ура!»" },
    @{ Id = "take_setup_4"; Title = "4. Тихий голос";     Prompt = "«Спокойный тихий разговор, как будто сейчас ночь.»" },
    @{ Id = "take_setup_5"; Title = "5. Проверка дикции"; Prompt = "«Раз, два, три, четыре, пять — с, ш, ч, р.»" }
)

$script:ActiveRecIdx = -1
$script:RecStartedAt = $null
$script:RecordedFlags = @($false, $false, $false, $false, $false)
$script:CalibrationDone = $false
$script:PhraseButtons = @()
$script:PhraseStatusLabels = @()

$RecTimer = New-Object System.Windows.Forms.Timer
$RecTimer.Interval = 200

for ($i = 0; $i -lt 5; $i++) {
    $rowY = 64 + ($i * 48)
    $row = New-Object System.Windows.Forms.Panel
    $row.Location = New-Object System.Drawing.Point(24, $rowY)
    $row.Size = New-Object System.Drawing.Size(692, 42)
    $row.BackColor = $ColCard
    $Page5.Controls.Add($row)

    $lblT = New-Object System.Windows.Forms.Label
    $lblT.Location = New-Object System.Drawing.Point(12, 4)
    $lblT.Size = New-Object System.Drawing.Size(445, 18)
    $lblT.Font = $FontSub
    $lblT.ForeColor = $ColText
    $lblT.Text = $PhraseTemplates[$i].Title
    $row.Controls.Add($lblT)

    $lblP = New-Object System.Windows.Forms.Label
    $lblP.Location = New-Object System.Drawing.Point(12, 22)
    $lblP.Size = New-Object System.Drawing.Size(445, 16)
    $lblP.Font = $FontSmall
    $lblP.ForeColor = $ColMuted
    $lblP.Text = $PhraseTemplates[$i].Prompt
    $row.Controls.Add($lblP)

    $lblSt = New-Object System.Windows.Forms.Label
    $lblSt.Location = New-Object System.Drawing.Point(460, 11)
    $lblSt.Size = New-Object System.Drawing.Size(116, 20)
    $lblSt.Font = $FontSmall
    $lblSt.ForeColor = $ColMuted
    $lblSt.TextAlign = "MiddleRight"
    $lblSt.Text = "Не записано"
    $row.Controls.Add($lblSt)
    $script:PhraseStatusLabels += $lblSt

    $btnRec = New-FlatButton "Записать" 584 96 $false
    $btnRec.Location = New-Object System.Drawing.Point(584, 6)
    $btnRec.Size = New-Object System.Drawing.Size(96, 30)
    $btnRec.Font = $FontSmall
    $btnRec.Tag = $i
    $row.Controls.Add($btnRec)
    $script:PhraseButtons += $btnRec
}

$BtnApplyCalib = New-FlatButton "Применить автонастройку" 24 235 $true
$BtnApplyCalib.Location = New-Object System.Drawing.Point(24, 314)
$BtnApplyCalib.Size = New-Object System.Drawing.Size(235, 36)
Set-ButtonVisual $BtnApplyCalib $false $true
$Page5.Controls.Add($BtnApplyCalib)

$LblCalibResult = New-Object System.Windows.Forms.Label
$LblCalibResult.Location = New-Object System.Drawing.Point(272, 314)
$LblCalibResult.Size = New-Object System.Drawing.Size(444, 72)
$LblCalibResult.Font = $FontSmall
$LblCalibResult.ForeColor = $ColMuted
$LblCalibResult.Text = "Запишите хотя бы 1–2 фразы (лучше все 5) и нажмите «Применить автонастройку», либо нажмите «Пропустить >»."
$Page5.Controls.Add($LblCalibResult)

function Stop-CurrentPhraseRecording() {
    if ($script:ActiveRecIdx -lt 0) { return }
    $idx = $script:ActiveRecIdx
    $script:ActiveRecIdx = -1
    $RecTimer.Stop()

    $samplesDir = Join-Path $script:InstalledDir "config\studio_samples"
    New-Item -ItemType Directory -Force -Path $samplesDir | Out-Null
    $baseName = $PhraseTemplates[$idx].Id
    $wavPath  = Join-Path $samplesDir "$baseName.wav"
    $txtPath  = Join-Path $samplesDir "$baseName.txt"

    if (Test-Path $wavPath) { Remove-Item -Path $wavPath -Force -ErrorAction SilentlyContinue }
    $ok = [VcMciRecorder]::StopAndSave($wavPath)
    $dur = if ($script:RecStartedAt) { ((Get-Date) - $script:RecStartedAt).TotalSeconds } else { 0 }
    if ($ok -and (Test-Path $wavPath) -and ((Get-Item $wavPath).Length -gt 8000)) {
        $cleanLabel = ($PhraseTemplates[$idx].Title -replace '^\d+\.\s*', '')
        [System.IO.File]::WriteAllText($txtPath, $cleanLabel, [System.Text.Encoding]::UTF8)
        $script:RecordedFlags[$idx] = $true
        $script:PhraseStatusLabels[$idx].Text = ("Записано ({0:N1} с)" -f $dur)
        $script:PhraseStatusLabels[$idx].ForeColor = $ColOk
        $script:PhraseButtons[$idx].Text = "Перезаписать"
    } else {
        $script:PhraseStatusLabels[$idx].Text = "Ошибка записи"
        $script:PhraseStatusLabels[$idx].ForeColor = $ColErr
        $script:PhraseButtons[$idx].Text = "Записать"
    }

    for ($j = 0; $j -lt 5; $j++) {
        Set-ButtonVisual $script:PhraseButtons[$j] $true $false
    }
    $anyRec = ($script:RecordedFlags -contains $true)
    Set-ButtonVisual $BtnApplyCalib $anyRec $true
}

$RecTimer.Add_Tick({
    if ($script:ActiveRecIdx -ge 0 -and $script:RecStartedAt) {
        $el = ((Get-Date) - $script:RecStartedAt).TotalSeconds
        $script:PhraseStatusLabels[$script:ActiveRecIdx].Text = ("Запись {0:N1} с..." -f $el)
        if ($el -ge 15.0) { Stop-CurrentPhraseRecording }
    }
})

for ($i = 0; $i -lt 5; $i++) {
    $script:PhraseButtons[$i].Add_Click({
        param($sender, $e)
        $idx = [int]$sender.Tag
        if ($script:ActiveRecIdx -eq $idx) {
            Stop-CurrentPhraseRecording
            return
        }
        if ($script:ActiveRecIdx -ge 0) {
            Stop-CurrentPhraseRecording
        }
        if ([VcMciRecorder]::StartRecording()) {
            $script:ActiveRecIdx = $idx
            $script:RecStartedAt = Get-Date
            for ($j = 0; $j -lt 5; $j++) {
                if ($j -eq $idx) {
                    $script:PhraseButtons[$j].Text = "Стоп"
                    $script:PhraseButtons[$j].BackColor = $ColErr
                    $script:PhraseButtons[$j].ForeColor = [System.Drawing.Color]::FromArgb(15, 18, 24)
                    $script:PhraseButtons[$j].FlatAppearance.BorderColor = $ColErr
                    $script:PhraseStatusLabels[$j].Text = "Запись 0.0 с..."
                    $script:PhraseStatusLabels[$j].ForeColor = $ColErr
                } else {
                    Set-ButtonVisual $script:PhraseButtons[$j] $false $false
                }
            }
            Set-ButtonVisual $BtnApplyCalib $false $true
            $RecTimer.Start()
        } else {
            $LblCalibResult.ForeColor = $ColErr
            $LblCalibResult.Text = "Не удалось открыть микрофон Windows. Проверьте подключение микрофона или пропустите этот шаг."
        }
    })
}

$BtnApplyCalib.Add_Click({
    if ($script:ActiveRecIdx -ge 0) { Stop-CurrentPhraseRecording }
    Set-ButtonVisual $BtnApplyCalib $false $true
    $LblCalibResult.ForeColor = $ColAccent
    $LblCalibResult.Text = "Анализ записей и настройка параметров микрофона..."
    [System.Windows.Forms.Application]::DoEvents()
    try {
        $sumFile = Join-Path $script:InstalledDir "config\calibration_summary.txt"
        if (Test-Path $sumFile) { Remove-Item -Path $sumFile -Force -ErrorAction SilentlyContinue }

        $psi = New-Object System.Diagnostics.ProcessStartInfo
        $psi.FileName = $script:InstalledExePath
        $psi.Arguments = "--calibrate-from-samples"
        $psi.WorkingDirectory = $script:InstalledDir
        $psi.UseShellExecute = $false
        $psi.CreateNoWindow = $true
        $proc = [System.Diagnostics.Process]::Start($psi)

        $deadline = (Get-Date).AddSeconds(10)
        while (-not $proc.HasExited -and (Get-Date) -lt $deadline) {
            Start-Sleep -Milliseconds 60
            [System.Windows.Forms.Application]::DoEvents()
        }
        if (-not $proc.HasExited) {
            try { $proc.Kill() } catch {}
            throw "Калибровка заняла слишком много времени."
        }

        if (Test-Path $sumFile) {
            $sum = (Get-Content -Path $sumFile -Raw -Encoding UTF8).Trim()
            $LblCalibResult.ForeColor = $ColOk
            $LblCalibResult.Text = "Автонастройка выполнена и сохранена!`r`n$sum"
        } else {
            $LblCalibResult.ForeColor = $ColOk
            $LblCalibResult.Text = "Записи сохранены и готовы для использования в приложении."
        }
        $script:CalibrationDone = $true
        $BtnNext.Text = "Далее >"
    } catch {
        $LblCalibResult.ForeColor = $ColErr
        $LblCalibResult.Text = "Автонастройка не завершена: $($_.Exception.Message)"
        Set-ButtonVisual $BtnApplyCalib $true $true
    }
})

# ==================== ШАГ 6: ЗАВЕРШЕНИЕ ====================
$Page6 = New-PagePanel

$LblDone = New-Object System.Windows.Forms.Label
$LblDone.Location = New-Object System.Drawing.Point(24, 18)
$LblDone.Size = New-Object System.Drawing.Size(692, 34)
$LblDone.Font = $FontTitle
$LblDone.ForeColor = $ColOk
$LblDone.Text = "$AppName успешно установлен!"
$Page6.Controls.Add($LblDone)

$DoneCard = New-Object System.Windows.Forms.Panel
$DoneCard.Location = New-Object System.Drawing.Point(24, 68)
$DoneCard.Size = New-Object System.Drawing.Size(692, 212)
$DoneCard.BackColor = $ColCard
$Page6.Controls.Add($DoneCard)

$LblDoneInfo = New-Object System.Windows.Forms.Label
$LblDoneInfo.Location = New-Object System.Drawing.Point(20, 18)
$LblDoneInfo.Size = New-Object System.Drawing.Size(652, 134)
$LblDoneInfo.Font = $FontBody
$LblDoneInfo.ForeColor = $ColText
$LblDoneInfo.Text = @"
Кратко о первом запуске:

  • Мастер за пару кликов подключит ваш микрофон и виртуальный аудиокабель.
  • Для работы в играх и мессенджерах потребуется бесплатный драйвер VB-Audio Virtual Cable —
    его можно установить прямо из окна приложения.
  • Дополнительные реалистичные голоса доступны во вкладке «Дополнения».
"@
$DoneCard.Controls.Add($LblDoneInfo)

$LinkVb = New-Object System.Windows.Forms.LinkLabel
$LinkVb.Location = New-Object System.Drawing.Point(20, 166)
$LinkVb.Size = New-Object System.Drawing.Size(652, 26)
$LinkVb.Font = $FontSmall
$LinkVb.LinkColor = $ColAccent
$LinkVb.Text = "Открыть официальный сайт VB-Audio Virtual Cable (vb-audio.com/Cable)"
$LinkVb.Add_LinkClicked({ try { Start-Process "https://vb-audio.com/Cable/" } catch {} })
$DoneCard.Controls.Add($LinkVb)

$ChkLaunch = New-Object System.Windows.Forms.CheckBox
$ChkLaunch.Location = New-Object System.Drawing.Point(24, 300)
$ChkLaunch.Size = New-Object System.Drawing.Size(500, 30)
$ChkLaunch.Font = $FontSub
$ChkLaunch.Checked = $true
$ChkLaunch.ForeColor = $ColText
$ChkLaunch.Text = "Запустить $AppName сразу после закрытия"
$Page6.Controls.Add($ChkLaunch)

# ==================== СОСТОЯНИЕ, УДАЛЕНИЕ СТАРОЙ ВЕРСИИ, ОТКАТ И УСТАНОВКА ====================
$script:CurrentStep = if ($IsUpgradeMode) { 0 } else { 1 }
$script:InstalledDir = ""
$script:InstalledExePath = ""
$script:IsPreUninstalling = $false
$script:IsInstalling = $false
$script:InstallTouchedSystem = $false
$script:CancelRequested = $false
$script:IsRollingBack = $false
$script:AllowDirectClose = $false
$script:UpgradeStashDir = ""
$script:UpgradeBackupDocsDir = ""

function Add-InstallLog([string]$Msg, [int]$Pct = -1) {
    if ($Pct -ge 0) { $ProgBar.Value = [Math]::Min(100, [Math]::Max(0, $Pct)) }
    $LblProgress.Text = $Msg
    $ts = (Get-Date).ToString("HH:mm:ss")
    $TxtLog.AppendText("[$ts] $Msg`r`n")
    [System.Windows.Forms.Application]::DoEvents()
}

function Set-PreUninstallProgress([string]$Msg, [int]$Pct) {
    $LblUpgStatus.Text = $Msg
    $ProgUpgBar.Value = [Math]::Min(100, [Math]::Max(0, $Pct))
    [System.Windows.Forms.Application]::DoEvents()
}

function Create-Shortcut([string]$LnkPath, [string]$Target, [string]$ArgsStr, [string]$WorkDir, [string]$Desc, [string]$IconPath = "") {
    $ws = New-Object -ComObject WScript.Shell
    $sc = $ws.CreateShortcut($LnkPath)
    $sc.TargetPath = $Target
    if ($ArgsStr) { $sc.Arguments = $ArgsStr }
    $sc.WorkingDirectory = $WorkDir
    $sc.Description = $Desc
    if (-not [string]::IsNullOrWhiteSpace($IconPath) -and (Test-Path $IconPath)) {
        $sc.IconLocation = "$IconPath,0"
    }
    $sc.Save()
}

function Copy-SelectedUserData([string]$FromDir, [string]$ToDir, [bool]$KeepTests, [bool]$KeepVoices, [bool]$KeepSettings, [bool]$KeepBase) {
    if ($KeepTests -and (Test-Path (Join-Path $FromDir "config\studio_samples"))) {
        $d = Join-Path $ToDir "config\studio_samples"
        New-Item -ItemType Directory -Force -Path $d | Out-Null
        Copy-Item -Path (Join-Path $FromDir "config\studio_samples\*") -Destination $d -Recurse -Force -ErrorAction SilentlyContinue
    }
    if ($KeepVoices) {
        if (Test-Path (Join-Path $FromDir "models\voices")) {
            $d = Join-Path $ToDir "models\voices"
            New-Item -ItemType Directory -Force -Path $d | Out-Null
            Copy-Item -Path (Join-Path $FromDir "models\voices\*") -Destination $d -Recurse -Force -ErrorAction SilentlyContinue
        }
        if (Test-Path (Join-Path $FromDir "assets\icons")) {
            $d = Join-Path $ToDir "assets\icons"
            New-Item -ItemType Directory -Force -Path $d | Out-Null
            Get-ChildItem -Path (Join-Path $FromDir "assets\icons") -File | Where-Object { $_.Name -notin @("app.ico", "uninstall.ico", "installer.ico") } | ForEach-Object {
                Copy-Item -Path $_.FullName -Destination (Join-Path $d $_.Name) -Force -ErrorAction SilentlyContinue
            }
        }
        if (Test-Path (Join-Path $FromDir "config\voices.yaml")) {
            New-Item -ItemType Directory -Force -Path (Join-Path $ToDir "config") | Out-Null
            Copy-Item -Path (Join-Path $FromDir "config\voices.yaml") -Destination (Join-Path $ToDir "config\voices.yaml") -Force -ErrorAction SilentlyContinue
        }
    }
    if ($KeepSettings) {
        New-Item -ItemType Directory -Force -Path (Join-Path $ToDir "config") | Out-Null
        foreach ($cf in @("app.yaml", "templates.yaml", "voices.yaml")) {
            $src = Join-Path $FromDir "config\$cf"
            if (Test-Path $src) { Copy-Item -Path $src -Destination (Join-Path $ToDir "config\$cf") -Force -ErrorAction SilentlyContinue }
        }
    }
    if ($KeepBase -and (Test-Path (Join-Path $FromDir "models\base"))) {
        $d = Join-Path $ToDir "models\base"
        New-Item -ItemType Directory -Force -Path $d | Out-Null
        Copy-Item -Path (Join-Path $FromDir "models\base\*") -Destination $d -Recurse -Force -ErrorAction SilentlyContinue
    }
}

function Run-PreInstallUninstall() {
    $script:IsPreUninstalling = $true
    Set-ButtonVisual $BtnNext $false $false $true
    Set-ButtonVisual $BtnCancel $false $false
    $ChkUpgKeepTests.Enabled = $false
    $ChkUpgKeepVoices.Enabled = $false
    $ChkUpgKeepSettings.Enabled = $false
    $ChkUpgKeepBase.Enabled = $false
    $ChkUpgRestoreToNew.Enabled = $false
    $BtnP0ClearAll.Enabled = $false

    try {
        Set-PreUninstallProgress "Закрытие программы и возврат обычного микрофона..." 15
        Get-Process -Name "vc-ui" -ErrorAction SilentlyContinue | ForEach-Object {
            try { $_.CloseMainWindow() | Out-Null } catch {}
        }
        Start-Sleep -Milliseconds 400
        Get-Process -Name "vc-ui" -ErrorAction SilentlyContinue | ForEach-Object {
            try { $_.Kill(); $_.WaitForExit(2500) | Out-Null } catch {}
        }
        Start-Sleep -Milliseconds 200

        $keepTests    = $ChkUpgKeepTests.Checked
        $keepVoices   = $ChkUpgKeepVoices.Checked
        $keepSettings = $ChkUpgKeepSettings.Checked
        $keepBase     = $ChkUpgKeepBase.Checked
        $keepAny      = $keepTests -or $keepVoices -or $keepSettings -or $keepBase

        if ($keepAny) {
            $stamp = (Get-Date).ToString("yyyyMMdd_HHmm")
            $script:UpgradeBackupDocsDir = Join-Path $DocsDir "VoIceChange_Backup_$stamp"
            Set-PreUninstallProgress "Сохранение выбранных данных в папку «Документы»..." 38
            Copy-SelectedUserData $ExistingInstallDir $script:UpgradeBackupDocsDir $keepTests $keepVoices $keepSettings $keepBase

            if ($ChkUpgRestoreToNew.Checked) {
                Set-PreUninstallProgress "Подготовка данных для переноса в новую версию..." 62
                $script:UpgradeStashDir = Join-Path $env:TEMP ("vc_upgrade_stash_" + [Guid]::NewGuid().ToString("N"))
                New-Item -ItemType Directory -Force -Path $script:UpgradeStashDir | Out-Null
                Copy-Item -Path (Join-Path $script:UpgradeBackupDocsDir "*") -Destination $script:UpgradeStashDir -Recurse -Force -ErrorAction SilentlyContinue
            }
        }

        Set-PreUninstallProgress "Удаление ярлыков и записи в Windows..." 78
        $deskLnk = Join-Path ([Environment]::GetFolderPath("Desktop")) "VoIceChange.lnk"
        if (Test-Path $deskLnk) { Remove-Item -Path $deskLnk -Force -ErrorAction SilentlyContinue }
        $smDir = Join-Path ([Environment]::GetFolderPath("Programs")) "VoIceChange"
        if (Test-Path $smDir) { Remove-Item -Path $smDir -Recurse -Force -ErrorAction SilentlyContinue }
        Remove-Item -Path $UninstRegKey -Force -ErrorAction SilentlyContinue

        Set-PreUninstallProgress "Удаление файлов предыдущей версии..." 92
        if (Test-Path $ExistingInstallDir) {
            Remove-Item -Path $ExistingInstallDir -Recurse -Force -ErrorAction SilentlyContinue
        }

        Set-PreUninstallProgress "Предыдущая версия полностью удалена! Переход к установке..." 100
        $LblUpgStatus.ForeColor = $ColOk
        $script:IsPreUninstalling = $false
        Start-Sleep -Milliseconds 450
        Set-Step 1
    } catch {
        $script:IsPreUninstalling = $false
        $LblUpgStatus.ForeColor = $ColErr
        $LblUpgStatus.Text = "Ошибка удаления: $($_.Exception.Message)"
        Set-ButtonVisual $BtnNext $true $false $true
        Set-ButtonVisual $BtnCancel $true $false
    }
}

function Run-ProcessCancellable([string]$FilePath, [string[]]$ArgList, [string]$WorkDir) {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = ($ArgList -join " ")
    $psi.WorkingDirectory = $WorkDir
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $proc = [System.Diagnostics.Process]::Start($psi)
    while (-not $proc.HasExited) {
        if ($script:CancelRequested) {
            try { $proc.Kill() } catch {}
            return -1
        }
        Start-Sleep -Milliseconds 80
        [System.Windows.Forms.Application]::DoEvents()
    }
    return $proc.ExitCode
}

function Invoke-InstallRollback() {
    if ($script:IsRollingBack) { return }
    $script:IsRollingBack = $true
    [VcMciRecorder]::Abort()
    $RecTimer.Stop()

    $Page0.Visible = $false; $Page1.Visible = $false; $Page2.Visible = $false
    $Page3.Visible = $false; $Page4.Visible = $true;  $Page5.Visible = $false; $Page6.Visible = $false
    $AccentBar.BackColor = $ColErr
    $LblStepTitle.Text = "Откат установки..."
    $LblStepSub.Text   = "Удаляются скопированные файлы, ярлыки и записи Windows"
    $LblStepNum.Text   = "Откат"
    $LblStepNum.ForeColor = $ColErr
    $LblProgress.ForeColor = $ColErr
    Set-ButtonVisual $BtnCancel $false $false
    Set-ButtonVisual $BtnBack $false $false
    Set-ButtonVisual $BtnNext $false $true

    Add-InstallLog "Отмена установки — выполняется откат изменений..." 15
    Start-Sleep -Milliseconds 180

    Get-Process -Name "vc-ui" -ErrorAction SilentlyContinue | ForEach-Object {
        try { $_.Kill(); $_.WaitForExit(1500) | Out-Null } catch {}
    }

    Add-InstallLog "Откат: удаление ярлыков..." 35
    $deskLnk = Join-Path ([Environment]::GetFolderPath("Desktop")) "VoIceChange.lnk"
    if (Test-Path $deskLnk) { Remove-Item -Path $deskLnk -Force -ErrorAction SilentlyContinue }
    $smDir = Join-Path ([Environment]::GetFolderPath("Programs")) "VoIceChange"
    if (Test-Path $smDir) { Remove-Item -Path $smDir -Recurse -Force -ErrorAction SilentlyContinue }
    Start-Sleep -Milliseconds 180

    Add-InstallLog "Откат: удаление записи в реестре Windows..." 58
    Remove-Item -Path $UninstRegKey -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 180

    Add-InstallLog "Откат: удаление скопированных файлов программы..." 82
    if (-not [string]::IsNullOrWhiteSpace($script:InstalledDir) -and (Test-Path $script:InstalledDir)) {
        try { Remove-Item -Path $script:InstalledDir -Recurse -Force -ErrorAction SilentlyContinue } catch {}
    }
    if (-not [string]::IsNullOrWhiteSpace($script:UpgradeStashDir) -and (Test-Path $script:UpgradeStashDir)) {
        Remove-Item -Path $script:UpgradeStashDir -Recurse -Force -ErrorAction SilentlyContinue
    }

    $extraNote = ""
    if (-not [string]::IsNullOrWhiteSpace($script:UpgradeBackupDocsDir) -and (Test-Path $script:UpgradeBackupDocsDir)) {
        $extraNote = "`r`n`r`nВаши сохранённые данные от предыдущей версии находятся в:`r`n$($script:UpgradeBackupDocsDir)"
    }

    Add-InstallLog "Откат завершён — все изменения отменены." 100
    Start-Sleep -Milliseconds 350

    [System.Windows.Forms.MessageBox]::Show(
        "Установка отменена. Все скопированные файлы, ярлыки и записи удалены.$extraNote",
        "Установка отменена",
        [System.Windows.Forms.MessageBoxButtons]::OK,
        [System.Windows.Forms.MessageBoxIcon]::Information
    ) | Out-Null

    $script:InstallTouchedSystem = $false
    $script:AllowDirectClose = $true
    $Form.Close()
}

function Install-ConverterInInstaller([string]$DstDir) {
    $convDst = Join-Path $DstDir "tools\rvc-converter"
    New-Item -ItemType Directory -Force -Path $convDst | Out-Null

    $convSrc = Join-Path $SourceDir "tools\rvc-converter"
    if (Test-Path (Join-Path $convSrc "convert.py")) {
        Get-ChildItem -Path $convSrc -File | Where-Object { $_.Extension -in @(".py", ".txt", ".md") } | ForEach-Object {
            Copy-Item -Path $_.FullName -Destination (Join-Path $convDst $_.Name) -Force
        }
    }
    if ($script:CancelRequested) { return }

    if (-not (Test-Path (Join-Path $convDst "convert.py"))) {
        Add-InstallLog "  Скачивание модуля конвертера с GitHub..." 64
        $tmpZip = Join-Path $convDst "converter_addon.zip"
        try {
            [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor 12288
        } catch {
            [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
        }
        try {
            $wc = New-Object System.Net.WebClient
            $wc.Headers.Add("User-Agent", "VoIceChange-Installer/1.0")
            $wc.DownloadFile($ConvZipUrl, $tmpZip)
            Expand-Archive -Path $tmpZip -DestinationPath $convDst -Force
            Remove-Item -Path $tmpZip -Force -ErrorAction SilentlyContinue
        } catch {
            Add-InstallLog "  Не удалось скачать скрипты конвертера — их можно установить позже в «Дополнениях»."
            return
        }
    }
    if ($script:CancelRequested) { return }

    $pyCmd = $null
    $pyPrefix = @()
    foreach ($cand in @(@("py", "-3"), @("python", ""), @("python3", ""))) {
        try {
            $a = if ($cand[1]) { @($cand[1], "--version") } else { @("--version") }
            $rc = Run-ProcessCancellable $cand[0] $a $convDst
            if ($rc -eq 0) {
                $pyCmd = $cand[0]
                if ($cand[1]) { $pyPrefix = @($cand[1]) }
                break
            }
        } catch {}
    }
    if ($script:CancelRequested) { return }

    if (-not $pyCmd) {
        Add-InstallLog "  Python 3 не найден — установите Python 3.10–3.12 и активируйте конвертер в «Дополнениях»."
        return
    }

    $venvDir = Join-Path $convDst "venv"
    $venvPy  = Join-Path $venvDir "Scripts\python.exe"
    if (-not (Test-Path $venvPy)) {
        Add-InstallLog "  Создание изолированного окружения конвертера (venv)..." 70
        $vArgs = $pyPrefix + @("-m", "venv", "`"$venvDir`"")
        $rc = Run-ProcessCancellable $pyCmd $vArgs $convDst
        if ($script:CancelRequested -or $rc -ne 0) { return }
    }

    Add-InstallLog "  Установка пакетов конвертера (2–4 минуты)..." 76
    $req = Join-Path $convDst "requirements.txt"
    $pipArgs = if (Test-Path $req) { @("-m", "pip", "install", "-r", "`"$req`"") } else { @("-m", "pip", "install", "torch>=2.2.2,<2.7.0", "numpy>=1.26.4,<2.2.0", "onnx>=1.16.0,<1.18.0", "onnxruntime>=1.19.2,<1.21.0", "onnxconverter-common>=1.14.0,<1.15.0", "faiss-cpu>=1.8.0,<1.10.0", "transformers>=4.40.0,<4.50.0", "huggingface-hub>=0.23.0,<0.30.0", "PyYAML>=6.0.1,<6.1") }
    $rc2 = Run-ProcessCancellable $venvPy $pipArgs $convDst
    if (-not $script:CancelRequested -and $rc2 -eq 0) {
        Add-InstallLog "  Дополнение «Конвертер готовых моделей голосов» установлено!" 84
    }
}

function Run-ActualInstall() {
    $script:IsInstalling = $true
    $script:CancelRequested = $false
    Set-ButtonVisual $BtnBack $false $false
    Set-ButtonVisual $BtnNext $false $true
    $BtnCancel.Visible = $true
    Set-ButtonVisual $BtnCancel $true $false

    try {
        $dst = $TxtInstallDir.Text.Trim()
        if ([string]::IsNullOrWhiteSpace($dst)) { throw "Укажите корректную папку установки." }
        $script:InstalledDir = $dst
        $script:InstallTouchedSystem = $true

        Add-InstallLog "Шаг 1/6: Подготовка папки установки..." 12
        Get-Process -Name "vc-ui" -ErrorAction SilentlyContinue | ForEach-Object {
            try { $_.Kill(); $_.WaitForExit(2000) | Out-Null } catch {}
        }
        foreach ($sub in @("", "catalog", "config", "models\base", "models\voices", "assets\icons")) {
            $p = if ($sub) { Join-Path $dst $sub } else { $dst }
            New-Item -ItemType Directory -Force -Path $p | Out-Null
        }
        if ($script:CancelRequested) { $script:IsInstalling = $false; Invoke-InstallRollback; return }

        Add-InstallLog "Шаг 2/6: Копирование приложения, аудиодвижка и иконок..." 36
        $exeSrc = if (Test-Path (Join-Path $SourceDir "vc-ui.exe")) {
            Join-Path $SourceDir "vc-ui.exe"
        } elseif (Test-Path (Join-Path $SourceDir "target\release\vc-ui.exe")) {
            Join-Path $SourceDir "target\release\vc-ui.exe"
        } else {
            throw "Не найден файл vc-ui.exe в $SourceDir."
        }
        Copy-Item -Path $exeSrc -Destination (Join-Path $dst "vc-ui.exe") -Force
        $script:InstalledExePath = Join-Path $dst "vc-ui.exe"

        foreach ($dll in @("onnxruntime.dll", "DirectML.dll", "onnxruntime_providers_shared.dll")) {
            foreach ($c in @(
                (Join-Path $SourceDir $dll),
                (Join-Path $SourceDir "target\release\$dll"),
                (Join-Path $SourceDir "libs\ort\$dll"),
                (Join-Path $SourceDir "libs\onnxruntime\$dll")
            )) {
                if (Test-Path $c) { Copy-Item -Path $c -Destination (Join-Path $dst $dll) -Force; break }
            }
        }

        # Копируем фирменные иконки .ico для ярлыков и панели управления Windows
        foreach ($icoName in @("app.ico", "uninstall.ico")) {
            foreach ($ic in @(
                (Join-Path $ScriptRoot "icons\$icoName"),
                (Join-Path $ScriptRoot $icoName)
            )) {
                if (Test-Path $ic) {
                    Copy-Item -Path $ic -Destination (Join-Path $dst "assets\icons\$icoName") -Force
                    break
                }
            }
        }
        $appIcoDst    = Join-Path $dst "assets\icons\app.ico"
        $uninstIcoDst = Join-Path $dst "assets\icons\uninstall.ico"

        $parent1 = Split-Path -Parent $ScriptRoot
        $parent2 = if ($parent1) { Split-Path -Parent $parent1 } else { "" }
        foreach ($doc in @("LICENSE", "TERMS_OF_USE.md", "THIRD_PARTY_NOTICES.md", "README.md")) {
            $cands = @((Join-Path $SourceDir $doc))
            if ($parent2) { $cands += (Join-Path $parent2 $doc) }
            foreach ($c in $cands) {
                if (Test-Path $c) { Copy-Item -Path $c -Destination (Join-Path $dst $doc) -Force; break }
            }
        }
        $catCands = @((Join-Path $SourceDir "catalog\voices_catalog.json"))
        if ($parent2) { $catCands += (Join-Path $parent2 "catalog\voices_catalog.json") }
        foreach ($cc in $catCands) {
            if (Test-Path $cc) {
                Copy-Item -Path $cc -Destination (Join-Path $dst "catalog\voices_catalog.json") -Force
                break
            }
        }
        if ($script:CancelRequested) { $script:IsInstalling = $false; Invoke-InstallRollback; return }

        Add-InstallLog "Шаг 3/6: Установка дополнительных компонентов..." 54
        if ($ChkBase -and $ChkBase.Checked) {
            $baseSrc = Join-Path $SourceDir "models\base"
            if (Test-Path $baseSrc) {
                Get-ChildItem -Path $baseSrc -Filter "*.onnx" | ForEach-Object {
                    if ($script:CancelRequested) { return }
                    Add-InstallLog "  Копирование модуля речи: $($_.Name)..."
                    Copy-Item -Path $_.FullName -Destination (Join-Path $dst "models\base\$($_.Name)") -Force
                }
            }
        }
        if ($script:CancelRequested) { $script:IsInstalling = $false; Invoke-InstallRollback; return }

        if ($ChkInstallConverter.Checked) {
            Install-ConverterInInstaller $dst
        }
        if ($script:CancelRequested) { $script:IsInstalling = $false; Invoke-InstallRollback; return }

        # Переносим сохранённые личные данные пользователя, если они были сохранены на шаге удаления старой версии
        if (-not [string]::IsNullOrWhiteSpace($script:UpgradeStashDir) -and (Test-Path $script:UpgradeStashDir)) {
            Add-InstallLog "Шаг 4/6: Перенос ваших сохранённых данных в новую версию..." 78
            Copy-Item -Path (Join-Path $script:UpgradeStashDir "*") -Destination $dst -Recurse -Force -ErrorAction SilentlyContinue
            Remove-Item -Path $script:UpgradeStashDir -Recurse -Force -ErrorAction SilentlyContinue
            $script:UpgradeStashDir = ""
        }

        Add-InstallLog "Шаг 5/6: Регистрация программы в Windows..." 86
        $uninstPsSrc = Join-Path $ScriptRoot "Uninstall-VoIceChange.ps1"
        if (Test-Path $uninstPsSrc) {
            $uninstPsDst = Join-Path $dst "Uninstall-VoIceChange.ps1"
            Copy-Item -Path $uninstPsSrc -Destination $uninstPsDst -Force
            try { (Get-Item $uninstPsDst).Attributes = [System.IO.FileAttributes]::Hidden } catch {}
        }

        $uninstLauncherTarget = ""
        $uninstExeSrc = Join-Path $ScriptRoot "Uninstall.exe"
        if (Test-Path $uninstExeSrc) {
            $uninstExeDst = Join-Path $dst "Uninstall.exe"
            Copy-Item -Path $uninstExeSrc -Destination $uninstExeDst -Force
            $uninstLauncherTarget = $uninstExeDst
        } else {
            $uninstBatSrc = Join-Path $ScriptRoot "Uninstall-VoIceChange.bat"
            if (Test-Path $uninstBatSrc) {
                $uninstBatDst = Join-Path $dst "Uninstall.bat"
                Copy-Item -Path $uninstBatSrc -Destination $uninstBatDst -Force
                $uninstLauncherTarget = $uninstBatDst
            }
        }

        New-Item -Path $UninstRegKey -Force | Out-Null
        $displayIconVal = if (Test-Path $appIcoDst) { $appIcoDst } else { $script:InstalledExePath }
        $uninstCmd = if ($uninstLauncherTarget.EndsWith(".exe")) {
            "`"$uninstLauncherTarget`""
        } else {
            "powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$(Join-Path $dst 'Uninstall-VoIceChange.ps1')`" -InstallDir `"$dst`""
        }
        Set-ItemProperty -Path $UninstRegKey -Name "DisplayName"     -Value $AppName
        Set-ItemProperty -Path $UninstRegKey -Name "DisplayVersion"  -Value $AppVersion
        Set-ItemProperty -Path $UninstRegKey -Name "Publisher"       -Value $Publisher
        Set-ItemProperty -Path $UninstRegKey -Name "InstallLocation" -Value $dst
        Set-ItemProperty -Path $UninstRegKey -Name "DisplayIcon"     -Value $displayIconVal
        Set-ItemProperty -Path $UninstRegKey -Name "UninstallString" -Value $uninstCmd
        Set-ItemProperty -Path $UninstRegKey -Name "URLInfoAbout"    -Value $RepoUrl
        Set-ItemProperty -Path $UninstRegKey -Name "NoModify"        -Value 1 -Type DWord
        Set-ItemProperty -Path $UninstRegKey -Name "NoRepair"        -Value 1 -Type DWord

        Add-InstallLog "Шаг 6/6: Создание ярлыков с фирменными иконками..." 95
        if ($ChkDesktop.Checked) {
            $desk = [Environment]::GetFolderPath("Desktop")
            Create-Shortcut (Join-Path $desk "VoIceChange.lnk") $script:InstalledExePath "" $dst "$AppName — изменение голоса" $appIcoDst
        }
        if ($ChkStartMenu.Checked) {
            $smDir = Join-Path ([Environment]::GetFolderPath("Programs")) "VoIceChange"
            New-Item -ItemType Directory -Force -Path $smDir | Out-Null
            Create-Shortcut (Join-Path $smDir "VoIceChange.lnk") $script:InstalledExePath "" $dst "Запустить $AppName" $appIcoDst
            if ($uninstLauncherTarget -and (Test-Path $uninstLauncherTarget)) {
                Create-Shortcut (Join-Path $smDir "Удалить VoIceChange.lnk") $uninstLauncherTarget "" $dst "Удалить $AppName" $uninstIcoDst
            }
        }
        if ($script:CancelRequested) { $script:IsInstalling = $false; Invoke-InstallRollback; return }

        # Снимаем метку загрузки из интернета (Zone.Identifier / Mark of the Web) с установленных файлов,
        # чтобы Windows 11 SmartScreen не блокировал повторно уже установленный vc-ui.exe, DLL и Uninstall.exe
        try {
            Get-ChildItem -Path $dst -Recurse -File -ErrorAction SilentlyContinue | Unblock-File -ErrorAction SilentlyContinue
        } catch {}

        Add-InstallLog "Готово! Файлы программы успешно установлены." 100
        $script:IsInstalling = $false
        Start-Sleep -Milliseconds 350
        Set-Step 5
    } catch {
        $script:IsInstalling = $false
        Add-InstallLog "ОШИБКА УСТАНОВКИ: $($_.Exception.Message)"
        $ans = [System.Windows.Forms.MessageBox]::Show(
            "Во время установки произошла ошибка:`r`n`r`n$($_.Exception.Message)`r`n`r`nОткатить частично скопированные файлы?",
            "Ошибка установки $AppName",
            [System.Windows.Forms.MessageBoxButtons]::YesNo,
            [System.Windows.Forms.MessageBoxIcon]::Error
        )
        if ($ans -eq [System.Windows.Forms.DialogResult]::Yes) {
            Invoke-InstallRollback
        } else {
            Set-ButtonVisual $BtnCancel $true $false
            Set-ButtonVisual $BtnBack $true $false
        }
    }
}

function Set-Step([int]$Step) {
    $script:CurrentStep = $Step
    $Page0.Visible = ($Step -eq 0)
    $Page1.Visible = ($Step -eq 1)
    $Page2.Visible = ($Step -eq 2)
    $Page3.Visible = ($Step -eq 3)
    $Page4.Visible = ($Step -eq 4)
    $Page5.Visible = ($Step -eq 5)
    $Page6.Visible = ($Step -eq 6)

    $dispStep = if ($IsUpgradeMode) { $Step + 1 } else { $Step }
    $LblStepNum.Text = "Шаг $dispStep из $TotalSteps"

    # По умолчанию возвращаем стандартный размер кнопки «Далее >» и бирюзовый акцент
    $BtnNext.Location = New-Object System.Drawing.Point(574, 15)
    $BtnNext.Size     = New-Object System.Drawing.Size(142, 36)
    $AccentBar.BackColor = $ColAccent
    $LblStepNum.ForeColor = $ColAccent
    if ($InstallerIcoObj) { $Form.Icon = $InstallerIcoObj }

    switch ($Step) {
        0 {
            $verStr = if ($ExistingVersion) { "v$ExistingVersion" } else { "предыдущая версия" }
            $AccentBar.BackColor = $ColErr
            $LblStepNum.ForeColor = $ColErr
            if ($UninstallIcoObj) { $Form.Icon = $UninstallIcoObj }
            $LblStepTitle.Text = "Удаление предыдущей версии"
            $LblStepSub.Text   = "Обнаружена установленная версия ($verStr) — удалите её перед установкой новой"
            $BtnBack.Visible   = $false
            $BtnCancel.Visible = $true
            Set-ButtonVisual $BtnCancel $true $false
            $BtnNext.Location  = New-Object System.Drawing.Point(496, 15)
            $BtnNext.Size      = New-Object System.Drawing.Size(220, 36)
            $BtnNext.Text      = "Удалить и продолжить >"
            Set-ButtonVisual $BtnNext $true $false $true
        }
        1 {
            $LblStepTitle.Text = "Установка $AppName"
            $LblStepSub.Text   = "Изменение голоса в реальном времени для Windows 10/11"
            $BtnBack.Visible   = $false
            $BtnCancel.Visible = $true
            Set-ButtonVisual $BtnCancel $true $false
            $BtnNext.Text      = "Далее >"
            Set-ButtonVisual $BtnNext $true $true
        }
        2 {
            $LblStepTitle.Text = "Лицензионное соглашение"
            $LblStepSub.Text   = "Ознакомьтесь с условиями использования программы"
            $BtnBack.Visible   = $true
            Set-ButtonVisual $BtnBack $true $false
            $BtnCancel.Visible = $true
            Set-ButtonVisual $BtnCancel $true $false
            $BtnNext.Text      = "Далее >"
            Set-ButtonVisual $BtnNext $ChkAccept.Checked $true
            $TxtLicense.SelectionStart = 0
            $TxtLicense.SelectionLength = 0
            $ChkAccept.Focus() | Out-Null
        }
        3 {
            $LblStepTitle.Text = "Параметры установки"
            $LblStepSub.Text   = "Выберите папку установки, ярлыки и дополнительные модули"
            $BtnBack.Visible   = $true
            Set-ButtonVisual $BtnBack $true $false
            $BtnCancel.Visible = $true
            Set-ButtonVisual $BtnCancel $true $false
            $BtnNext.Text      = "Установить"
            Set-ButtonVisual $BtnNext $true $true
        }
        4 {
            $LblStepTitle.Text = "Идёт установка..."
            $LblStepSub.Text   = "Подождите, пока файлы программы копируются на компьютер"
            $BtnBack.Visible   = $false
            $BtnCancel.Visible = $true
            Set-ButtonVisual $BtnCancel $true $false
            Set-ButtonVisual $BtnNext $false $true
            $Form.Refresh()
            Run-ActualInstall
        }
        5 {
            $LblStepTitle.Text = "Настройка микрофона (по желанию)"
            $LblStepSub.Text   = "Запишите до 5 коротких фраз для автонастройки под ваше устройство"
            $BtnBack.Visible   = $false
            $BtnCancel.Visible = $true
            Set-ButtonVisual $BtnCancel $true $false
            $BtnNext.Text      = if ($script:CalibrationDone) { "Далее >" } else { "Пропустить >" }
            Set-ButtonVisual $BtnNext $true $true
        }
        6 {
            $LblStepTitle.Text = "Установка завершена"
            $LblStepSub.Text   = "$AppName готов к работе"
            $BtnBack.Visible   = $false
            $BtnCancel.Visible = $false
            $BtnNext.Text      = "Готово"
            Set-ButtonVisual $BtnNext $true $true
        }
    }
}

$ChkAccept.Add_CheckedChanged({
    if ($script:CurrentStep -eq 2) {
        Set-ButtonVisual $BtnNext $ChkAccept.Checked $true
    }
})

$BtnBack.Add_Click({
    if ($script:CurrentStep -gt 1 -and $script:CurrentStep -lt 4) { Set-Step ($script:CurrentStep - 1) }
})

$BtnNext.Add_Click({
    try {
        if ($script:CurrentStep -eq 0) {
            Run-PreInstallUninstall
        } elseif ($script:CurrentStep -lt 4) {
            Set-Step ($script:CurrentStep + 1)
        } elseif ($script:CurrentStep -eq 5) {
            if ($script:ActiveRecIdx -ge 0) { Stop-CurrentPhraseRecording }
            Set-Step 6
        } elseif ($script:CurrentStep -eq 6) {
            $script:AllowDirectClose = $true
            if ($ChkLaunch.Checked -and (Test-Path $script:InstalledExePath)) {
                try {
                    try { Unblock-File -Path $script:InstalledExePath -ErrorAction SilentlyContinue } catch {}
                    Start-Process -FilePath $script:InstalledExePath -WorkingDirectory $script:InstalledDir -ErrorAction Stop
                } catch {
                    $errText = $_.Exception.Message
                    $isCancelled = ($errText -match "отменена пользователем") -or ($errText -match "canceled by the user") -or ($errText -match "1223")
                    $hint = if ($isCancelled) {
                        "Запуск VoIceChange был отменён или остановлен защитой Windows (SmartScreen).`r`n`r`nПриложение уже установлено — вы можете запустить его с Рабочего стола или из меню «Пуск». Если появится окно защиты Windows, нажмите «Подробнее» → «Выполнить в любом случае»."
                    } else {
                        "Приложение установлено, но не удалось запустить его автоматически:`r`n$errText`r`n`r`nВы можете открыть VoIceChange с Рабочего стола или из меню «Пуск»."
                    }
                    [System.Windows.Forms.MessageBox]::Show(
                        $hint,
                        "VoIceChange Manager",
                        [System.Windows.Forms.MessageBoxButtons]::OK,
                        [System.Windows.Forms.MessageBoxIcon]::Information
                    ) | Out-Null
                }
            }
            $Form.Close()
        }
    } catch {
        [System.Windows.Forms.MessageBox]::Show(
            "Произошла ошибка:`r`n$($_.Exception.Message)",
            "Ошибка установки $AppName",
            [System.Windows.Forms.MessageBoxButtons]::OK,
            [System.Windows.Forms.MessageBoxIcon]::Error
        ) | Out-Null
    }
})

function Request-InstallerCancel() {
    if ($script:IsRollingBack -or $script:IsPreUninstalling) { return }
    $msg = if ($script:InstallTouchedSystem) {
        "Вы уверены, что хотите отменить установку?`r`n`r`nВсе уже скопированные файлы, ярлыки и записи будут удалены (выполнится откат)."
    } else {
        "Вы уверены, что хотите прервать установку $AppName?"
    }
    $ans = [System.Windows.Forms.MessageBox]::Show(
        $msg,
        "Отмена установки",
        [System.Windows.Forms.MessageBoxButtons]::YesNo,
        [System.Windows.Forms.MessageBoxIcon]::Question
    )
    if ($ans -eq [System.Windows.Forms.DialogResult]::Yes) {
        if ($script:IsInstalling) {
            $script:CancelRequested = $true
            Set-ButtonVisual $BtnCancel $false $false
            $LblProgress.ForeColor = $ColErr
            $LblProgress.Text = "Отмена установки — подготовка к откату..."
        } elseif ($script:InstallTouchedSystem) {
            Invoke-InstallRollback
        } else {
            if (-not [string]::IsNullOrWhiteSpace($script:UpgradeStashDir) -and (Test-Path $script:UpgradeStashDir)) {
                Remove-Item -Path $script:UpgradeStashDir -Recurse -Force -ErrorAction SilentlyContinue
            }
            $script:AllowDirectClose = $true
            $Form.Close()
        }
    }
}

$BtnCancel.Add_Click({ Request-InstallerCancel })

$Form.Add_FormClosing({
    param($sender, $e)
    [VcMciRecorder]::Abort()
    if (-not $script:AllowDirectClose -and $script:CurrentStep -lt 6 -and -not $script:IsRollingBack) {
        $e.Cancel = $true
        Request-InstallerCancel
    }
})

if ($IsUpgradeMode) { Set-Step 0 } else { Set-Step 1 }
[void]$Form.ShowDialog()
