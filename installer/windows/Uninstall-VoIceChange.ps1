#Requires -Version 5.1
<#
  VoIceChange Manager — Деинсталлятор для Windows 10/11
  Своя иконка окна и панели задач (без значка PowerShell), проверка наличия установки,
  сохранение выбранных данных, полоса прогресса и инструкция по удалению VB-Cable.
#>
[CmdletBinding()]
param(
    [string]$InstallDir = "",
    [switch]$BackupOnly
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

# Отдельный AppUserModelID, чтобы Windows показывала нашу иконку удаления на панели задач, а не значок PowerShell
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
try { [VcShellAppId]::SetCurrentProcessExplicitAppUserModelID("VoIceChange.Uninstaller.1.0") | Out-Null } catch {}

$ScriptHere = Split-Path -Parent $MyInvocation.MyCommand.Path
$UninstRegKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\VoIceChange"
$RegLocation = ""
if (Test-Path $UninstRegKey) {
    try {
        $props = Get-ItemProperty -Path $UninstRegKey -ErrorAction SilentlyContinue
        if ($props -and $props.InstallLocation) { $RegLocation = [string]$props.InstallLocation }
    } catch {}
}

# Определяем реальную папку установленного приложения (и проверяем, установлено ли оно вообще!)
$ResolvedDir = ""
if (-not [string]::IsNullOrWhiteSpace($InstallDir) -and (Test-Path (Join-Path $InstallDir "vc-ui.exe"))) {
    $ResolvedDir = $InstallDir
} elseif (-not [string]::IsNullOrWhiteSpace($RegLocation) -and (Test-Path (Join-Path $RegLocation "vc-ui.exe"))) {
    $ResolvedDir = $RegLocation
} else {
    $DefaultDir = Join-Path $env:LOCALAPPDATA "Programs\VoIceChange"
    if ($ScriptHere -and (Test-Path (Join-Path $ScriptHere "vc-ui.exe"))) {
        $ResolvedDir = $ScriptHere
    } elseif (Test-Path (Join-Path $DefaultDir "vc-ui.exe")) {
        $ResolvedDir = $DefaultDir
    }
}

if ([string]::IsNullOrWhiteSpace($ResolvedDir)) {
    [System.Windows.Forms.MessageBox]::Show(
        "Приложение VoIceChange Manager не установлено на этом компьютере.",
        "VoIceChange Manager",
        [System.Windows.Forms.MessageBoxButtons]::OK,
        [System.Windows.Forms.MessageBoxIcon]::Information
    ) | Out-Null
    return
}
$InstallDir = $ResolvedDir
$LocalDataDir = Join-Path $env:LOCALAPPDATA "VoIceChange"
$DataDir = if ((Test-Path (Join-Path $InstallDir "portable.txt")) -or (Test-Path (Join-Path $InstallDir "config"))) {
    $InstallDir
} elseif (Test-Path $LocalDataDir) {
    $LocalDataDir
} else {
    $InstallDir
}

function Resolve-DataSubPath([string]$RelPath) {
    $pData = Join-Path $DataDir $RelPath
    if (Test-Path $pData) { return $pData }
    $pInst = Join-Path $InstallDir $RelPath
    if (Test-Path $pInst) { return $pInst }
    return $pData
}

$DocsDir = [Environment]::GetFolderPath("MyDocuments")
$BackupPreviewDir = Join-Path $DocsDir ("VoIceChange_Backup_" + (Get-Date).ToString("yyyyMMdd_HHmm"))

$ColBg       = [System.Drawing.Color]::FromArgb(15, 20, 30)
$ColCard     = [System.Drawing.Color]::FromArgb(24, 31, 46)
$ColInput    = [System.Drawing.Color]::FromArgb(18, 24, 36)
$ColBorder   = [System.Drawing.Color]::FromArgb(52, 66, 92)
$ColAccent   = [System.Drawing.Color]::FromArgb(56, 189, 248)
$ColErr      = [System.Drawing.Color]::FromArgb(248, 113, 113)
$ColText     = [System.Drawing.Color]::FromArgb(241, 245, 249)
$ColMuted    = [System.Drawing.Color]::FromArgb(148, 163, 184)
$ColBtnDark  = [System.Drawing.Color]::FromArgb(35, 45, 66)
$ColBtnDisBg = [System.Drawing.Color]::FromArgb(42, 50, 66)
$ColBtnDisFg = [System.Drawing.Color]::FromArgb(115, 128, 150)

$FontTitle  = New-Object System.Drawing.Font("Segoe UI", 14.5, [System.Drawing.FontStyle]::Bold)
$FontSub    = New-Object System.Drawing.Font("Segoe UI", 10, [System.Drawing.FontStyle]::Bold)
$FontBody   = New-Object System.Drawing.Font("Segoe UI", 9.5)
$FontSmall  = New-Object System.Drawing.Font("Segoe UI", 8.5)
$FontMono   = New-Object System.Drawing.Font("Consolas", 8)

$Form = New-Object System.Windows.Forms.Form
$Form.Text = "Удаление VoIceChange Manager"
$Form.AutoScaleMode = [System.Windows.Forms.AutoScaleMode]::None
$Form.ClientSize = New-Object System.Drawing.Size(660, 446)
$Form.StartPosition = "CenterScreen"
$Form.FormBorderStyle = "FixedDialog"
$Form.MaximizeBox = $false
$Form.ShowInTaskbar = $true
$Form.BackColor = $ColBg
$Form.ForeColor = $ColText

# Устанавливаем фирменную иконку удаления на окно и панель задач
foreach ($icoCand in @(
    (Join-Path $InstallDir "assets\icons\uninstall.ico"),
    (Join-Path $ScriptHere "icons\uninstall.ico"),
    (Join-Path $ScriptHere "uninstall.ico")
)) {
    if (Test-Path $icoCand) {
        try { $Form.Icon = New-Object System.Drawing.Icon($icoCand); break } catch {}
    }
}
$Form.Add_Shown({ $Form.TopMost = $true; $Form.Activate(); $Form.TopMost = $false })

$Header = New-Object System.Windows.Forms.Panel
$Header.Dock = "Top"
$Header.Height = 72
$Header.BackColor = $ColCard
$Form.Controls.Add($Header)

$AccentBar = New-Object System.Windows.Forms.Panel
$AccentBar.Dock = "Bottom"
$AccentBar.Height = 2
$AccentBar.BackColor = $ColErr
$Header.Controls.Add($AccentBar)

$LblTitle = New-Object System.Windows.Forms.Label
$LblTitle.Location = New-Object System.Drawing.Point(22, 12)
$LblTitle.Size = New-Object System.Drawing.Size(616, 28)
$LblTitle.Font = $FontTitle
$LblTitle.Text = "Удаление VoIceChange Manager"
$Header.Controls.Add($LblTitle)

$LblSub = New-Object System.Windows.Forms.Label
$LblSub.Location = New-Object System.Drawing.Point(24, 42)
$LblSub.Size = New-Object System.Drawing.Size(616, 20)
$LblSub.Font = $FontSmall
$LblSub.ForeColor = $ColMuted
$LblSub.Text = "Выберите, нужно ли сохранить ваши личные данные перед удалением программы."
$Header.Controls.Add($LblSub)

$Footer = New-Object System.Windows.Forms.Panel
$Footer.Dock = "Bottom"
$Footer.Height = 64
$Footer.BackColor = $ColCard
$Form.Controls.Add($Footer)

$FooterBorder = New-Object System.Windows.Forms.Panel
$FooterBorder.Dock = "Top"
$FooterBorder.Height = 1
$FooterBorder.BackColor = $ColBorder
$Footer.Controls.Add($FooterBorder)

$BtnCancel = New-Object System.Windows.Forms.Button
$BtnCancel.Text = "Отмена"
$BtnCancel.Location = New-Object System.Drawing.Point(22, 14)
$BtnCancel.Size = New-Object System.Drawing.Size(115, 36)
$BtnCancel.FlatStyle = "Flat"
$BtnCancel.BackColor = $ColBtnDark
$BtnCancel.ForeColor = $ColText
$BtnCancel.FlatAppearance.BorderColor = $ColBorder
$BtnCancel.Font = $FontSub
$BtnCancel.Cursor = "Hand"
$Footer.Controls.Add($BtnCancel)

$BtnRemove = New-Object System.Windows.Forms.Button
$BtnRemove.Text = if ($BackupOnly) { "Сохранить выбранное" } else { "Удалить" }
$BtnRemove.Location = New-Object System.Drawing.Point(478, 14)
$BtnRemove.Size = New-Object System.Drawing.Size(160, 36)
$BtnRemove.FlatStyle = "Flat"
$BtnRemove.BackColor = $ColErr
$BtnRemove.ForeColor = [System.Drawing.Color]::FromArgb(15, 18, 24)
$BtnRemove.FlatAppearance.BorderColor = $ColErr
$BtnRemove.Font = $FontSub
$BtnRemove.Cursor = "Hand"
$Footer.Controls.Add($BtnRemove)

$Body = New-Object System.Windows.Forms.Panel
$Body.Dock = "Fill"
$Body.BackColor = $ColBg
$Form.Controls.Add($Body)
$Body.BringToFront()

$Card = New-Object System.Windows.Forms.Panel
$Card.Location = New-Object System.Drawing.Point(22, 16)
$Card.Size = New-Object System.Drawing.Size(616, 206)
$Card.BackColor = $ColCard
$Body.Controls.Add($Card)

$LblKeepHdr = New-Object System.Windows.Forms.Label
$LblKeepHdr.Location = New-Object System.Drawing.Point(16, 14)
$LblKeepHdr.Size = New-Object System.Drawing.Size(584, 24)
$LblKeepHdr.Font = $FontSub
$LblKeepHdr.Text = "Сохранить перед удалением (резервная копия в папке «Документы»):"
$Card.Controls.Add($LblKeepHdr)

$ChkKeepTests = New-Object System.Windows.Forms.CheckBox
$ChkKeepTests.Location = New-Object System.Drawing.Point(18, 46)
$ChkKeepTests.Size = New-Object System.Drawing.Size(580, 26)
$ChkKeepTests.Font = $FontBody
$ChkKeepTests.Checked = $true
$ChkKeepTests.Text = "Сохранить записанные тестовые образцы голоса"
$Card.Controls.Add($ChkKeepTests)

$ChkKeepVoices = New-Object System.Windows.Forms.CheckBox
$ChkKeepVoices.Location = New-Object System.Drawing.Point(18, 78)
$ChkKeepVoices.Size = New-Object System.Drawing.Size(580, 26)
$ChkKeepVoices.Font = $FontBody
$ChkKeepVoices.Checked = $true
$ChkKeepVoices.Text = "Сохранить скачанные и добавленные голоса"
$Card.Controls.Add($ChkKeepVoices)

$ChkKeepSettings = New-Object System.Windows.Forms.CheckBox
$ChkKeepSettings.Location = New-Object System.Drawing.Point(18, 110)
$ChkKeepSettings.Size = New-Object System.Drawing.Size(580, 26)
$ChkKeepSettings.Font = $FontBody
$ChkKeepSettings.Checked = $false
$ChkKeepSettings.Text = "Сохранить настройки программы и горячие клавиши"
$Card.Controls.Add($ChkKeepSettings)

$ChkKeepBase = New-Object System.Windows.Forms.CheckBox
$ChkKeepBase.Location = New-Object System.Drawing.Point(18, 142)
$ChkKeepBase.Size = New-Object System.Drawing.Size(580, 26)
$ChkKeepBase.Font = $FontBody
$ChkKeepBase.Checked = $false
$ChkKeepBase.Text = "Сохранить движок реалистичных голосов (~530 МБ)"
$Card.Controls.Add($ChkKeepBase)

$BtnClearAll = New-Object System.Windows.Forms.LinkLabel
$BtnClearAll.Location = New-Object System.Drawing.Point(18, 174)
$BtnClearAll.Size = New-Object System.Drawing.Size(340, 22)
$BtnClearAll.Font = $FontSmall
$BtnClearAll.LinkColor = $ColErr
$BtnClearAll.Text = "Снять все галочки (удалить все файлы полностью)"
$BtnClearAll.Add_LinkClicked({
    $ChkKeepTests.Checked = $false
    $ChkKeepVoices.Checked = $false
    $ChkKeepSettings.Checked = $false
    $ChkKeepBase.Checked = $false
})
$Card.Controls.Add($BtnClearAll)

# Полоса загрузки и статус удаления
$LblStatus = New-Object System.Windows.Forms.Label
$LblStatus.Location = New-Object System.Drawing.Point(22, 232)
$LblStatus.Size = New-Object System.Drawing.Size(616, 20)
$LblStatus.Font = $FontSmall
$LblStatus.ForeColor = $ColAccent
$LblStatus.Text = "Готово к удалению."
$Body.Controls.Add($LblStatus)

$ProgBar = New-Object System.Windows.Forms.ProgressBar
$ProgBar.Location = New-Object System.Drawing.Point(22, 256)
$ProgBar.Size = New-Object System.Drawing.Size(616, 18)
$ProgBar.Minimum = 0
$ProgBar.Maximum = 100
$ProgBar.Style = "Continuous"
$Body.Controls.Add($ProgBar)

# Галочка «Расширенные примечания»
$ChkAdvanced = New-Object System.Windows.Forms.CheckBox
$ChkAdvanced.Location = New-Object System.Drawing.Point(22, 282)
$ChkAdvanced.Size = New-Object System.Drawing.Size(320, 24)
$ChkAdvanced.Font = $FontSmall
$ChkAdvanced.ForeColor = $ColMuted
$ChkAdvanced.Checked = $false
$ChkAdvanced.Text = "Расширенные примечания"
$Body.Controls.Add($ChkAdvanced)

$TxtAdvanced = New-Object System.Windows.Forms.TextBox
$TxtAdvanced.Location = New-Object System.Drawing.Point(22, 312)
$TxtAdvanced.Size = New-Object System.Drawing.Size(616, 178)
$TxtAdvanced.Multiline = $true
$TxtAdvanced.ReadOnly = $true
$TxtAdvanced.TabStop = $false
$TxtAdvanced.ScrollBars = "Vertical"
$TxtAdvanced.BackColor = $ColInput
$TxtAdvanced.ForeColor = $ColMuted
$TxtAdvanced.Font = $FontMono
$TxtAdvanced.BorderStyle = "FixedSingle"
$TxtAdvanced.Visible = $false
$TxtAdvanced.Text = @"
Папка установленного приложения:
  $InstallDir

Папка пользовательских данных:
  $DataDir

Папка резервной копии (если выбрано сохранение):
  $BackupPreviewDir

Полные пути сохраняемых данных:
  • Образцы голоса:  $(Resolve-DataSubPath 'config\studio_samples')
  • Модели голосов:  $(Resolve-DataSubPath 'models\voices')  и  $(Resolve-DataSubPath 'assets\icons')
  • Настройки YAML:  $(Resolve-DataSubPath 'config\app.yaml'), templates.yaml, voices.yaml
  • Движок RVC:      $(Resolve-DataSubPath 'models\base')

Как удалить сторонний драйвер VB-Audio Virtual Cable (если он больше не нужен):
  VB-CABLE не удаляется автоматически, так как может использоваться другими программами.
  Способ 1 (через Windows):
    Нажмите Win+X -> «Диспетчер устройств» -> «Звуковые, игровые и видеоустройства» ->
    ПКМ по «VB-Audio Virtual Cable» -> «Удалить устройство» (отметьте «Удалить программы
    драйверов») и перезагрузите ПК.
  Способ 2 (через установщик VB-CABLE):
    Запустите VBCABLE_Setup_x64.exe от имени администратора и нажмите «Remove Driver»,
    затем перезагрузите компьютер.
"@
$Body.Controls.Add($TxtAdvanced)

$ChkAdvanced.Add_CheckedChanged({
    $TxtAdvanced.Visible = $ChkAdvanced.Checked
    if ($ChkAdvanced.Checked) {
        $TxtAdvanced.SelectionStart = 0
        $TxtAdvanced.SelectionLength = 0
        $Form.ClientSize = New-Object System.Drawing.Size(660, 636)
    } else {
        $Form.ClientSize = New-Object System.Drawing.Size(660, 446)
    }
})

function Set-UninstallProgress([string]$Msg, [int]$Pct) {
    $LblStatus.Text = $Msg
    $ProgBar.Value = [Math]::Min(100, [Math]::Max(0, $Pct))
    [System.Windows.Forms.Application]::DoEvents()
}

$BtnCancel.Add_Click({ $Form.Close() })

$script:IsUninstalling = $false
$Form.Add_FormClosing({
    param($sender, $e)
    if ($script:IsUninstalling) { $e.Cancel = $true }
})

$BtnRemove.Add_Click({
    $script:IsUninstalling = $true
    $BtnRemove.Enabled = $false
    $BtnRemove.BackColor = $ColBtnDisBg
    $BtnRemove.ForeColor = $ColBtnDisFg
    $BtnCancel.Enabled = $false
    $BtnCancel.BackColor = $ColBtnDisBg
    $BtnCancel.ForeColor = $ColBtnDisFg
    try {
        Set-UninstallProgress "Закрытие программы и возврат обычного микрофона..." 15
        Get-Process -Name "vc-ui" -ErrorAction SilentlyContinue | ForEach-Object {
            try { $_.CloseMainWindow() | Out-Null } catch {}
        }
        Start-Sleep -Milliseconds 400
        Get-Process -Name "vc-ui" -ErrorAction SilentlyContinue | ForEach-Object {
            try { $_.Kill(); $_.WaitForExit(2500) | Out-Null } catch {}
        }
        Start-Sleep -Milliseconds 250

        $keepAny = $ChkKeepTests.Checked -or $ChkKeepVoices.Checked -or $ChkKeepSettings.Checked -or $ChkKeepBase.Checked
        $backupRoot = ""
        if ($keepAny) {
            $stamp = (Get-Date).ToString("yyyyMMdd_HHmm")
            $backupRoot = Join-Path $DocsDir "VoIceChange_Backup_$stamp"
            Set-UninstallProgress "Сохранение выбранных данных в папку «Документы»..." 35

            $srcSamples = Resolve-DataSubPath "config\studio_samples"
            if ($ChkKeepTests.Checked -and (Test-Path $srcSamples)) {
                $d = Join-Path $backupRoot "config\studio_samples"
                New-Item -ItemType Directory -Force -Path $d | Out-Null
                Copy-Item -Path (Join-Path $srcSamples "*") -Destination $d -Recurse -Force -ErrorAction SilentlyContinue
            }
            Set-UninstallProgress "Сохранение моделей голосов..." 48
            if ($ChkKeepVoices.Checked) {
                $srcVoices = Resolve-DataSubPath "models\voices"
                if (Test-Path $srcVoices) {
                    $d = Join-Path $backupRoot "models\voices"
                    New-Item -ItemType Directory -Force -Path $d | Out-Null
                    Copy-Item -Path (Join-Path $srcVoices "*") -Destination $d -Recurse -Force -ErrorAction SilentlyContinue
                }
                $srcIcons = Resolve-DataSubPath "assets\icons"
                if (Test-Path $srcIcons) {
                    $d = Join-Path $backupRoot "assets\icons"
                    New-Item -ItemType Directory -Force -Path $d | Out-Null
                    Get-ChildItem -Path $srcIcons -File | Where-Object { $_.Name -notin @("app.ico", "uninstall.ico", "installer.ico") } | ForEach-Object {
                        Copy-Item -Path $_.FullName -Destination (Join-Path $d $_.Name) -Force -ErrorAction SilentlyContinue
                    }
                }
                $srcVoicesYaml = Resolve-DataSubPath "config\voices.yaml"
                if (Test-Path $srcVoicesYaml) {
                    New-Item -ItemType Directory -Force -Path (Join-Path $backupRoot "config") | Out-Null
                    Copy-Item -Path $srcVoicesYaml -Destination (Join-Path $backupRoot "config\voices.yaml") -Force
                }
            }
            Set-UninstallProgress "Сохранение настроек..." 58
            if ($ChkKeepSettings.Checked) {
                New-Item -ItemType Directory -Force -Path (Join-Path $backupRoot "config") | Out-Null
                foreach ($cf in @("app.yaml", "templates.yaml", "voices.yaml")) {
                    $src = Resolve-DataSubPath "config\$cf"
                    if (Test-Path $src) { Copy-Item -Path $src -Destination (Join-Path $backupRoot "config\$cf") -Force }
                }
            }
            $srcBase = Resolve-DataSubPath "models\base"
            if ($ChkKeepBase.Checked -and (Test-Path $srcBase)) {
                Set-UninstallProgress "Сохранение движка реалистичных голосов..." 68
                $d = Join-Path $backupRoot "models\base"
                New-Item -ItemType Directory -Force -Path $d | Out-Null
                Copy-Item -Path (Join-Path $srcBase "*") -Destination $d -Recurse -Force -ErrorAction SilentlyContinue
            }
        }

        if ($BackupOnly) {
            Set-UninstallProgress "Готово!" 100
            $bMsg = if ($keepAny -and (Test-Path $backupRoot)) {
                "Выбранные данные сохранены в папку:`r`n$backupRoot"
            } else {
                "Резервное копирование пропущено."
            }
            [System.Windows.Forms.MessageBox]::Show(
                $bMsg,
                "Сохранение данных",
                [System.Windows.Forms.MessageBoxButtons]::OK,
                [System.Windows.Forms.MessageBoxIcon]::Information
            ) | Out-Null
            $script:IsUninstalling = $false
            $Form.Close()
            return
        }

        Set-UninstallProgress "Удаление ярлыков и записи в Windows..." 80
        $deskLnk = Join-Path ([Environment]::GetFolderPath("Desktop")) "VoIceChange.lnk"
        if (Test-Path $deskLnk) { Remove-Item -Path $deskLnk -Force -ErrorAction SilentlyContinue }
        $smDir = Join-Path ([Environment]::GetFolderPath("Programs")) "VoIceChange"
        if (Test-Path $smDir) { Remove-Item -Path $smDir -Recurse -Force -ErrorAction SilentlyContinue }
        Remove-Item -Path $UninstRegKey -Force -ErrorAction SilentlyContinue

        if ((Test-Path (Join-Path $InstallDir "vc-ui.exe")) -or (Test-Path (Join-Path $InstallDir "Uninstall-VoIceChange.ps1"))) {
            Set-UninstallProgress "Удаление файлов программы..." 92
            Get-ChildItem -Path $InstallDir -Force | Where-Object {
                $_.Name -notin @("Uninstall-VoIceChange.ps1", "Uninstall-VoIceChange.bat", "Uninstall.bat", "Uninstall.exe")
            } | ForEach-Object {
                Remove-Item -Path $_.FullName -Recurse -Force -ErrorAction SilentlyContinue
            }
            if ($DataDir -ne $InstallDir -and (Test-Path $DataDir)) {
                Remove-Item -Path $DataDir -Recurse -Force -ErrorAction SilentlyContinue
            }
            $cleanupCmd = "/C ping 127.0.0.1 -n 3 >nul & rmdir /S /Q `"$InstallDir`""
            Start-Process -FilePath "cmd.exe" -ArgumentList $cleanupCmd -WindowStyle Hidden
        }

        Set-UninstallProgress "Удаление завершено!" 100
        Start-Sleep -Milliseconds 250
        $doneMsg = if ($keepAny -and (Test-Path $backupRoot)) {
            "VoIceChange Manager удалён.`r`n`r`nВаши сохранённые данные находятся здесь:`r`n$backupRoot"
        } else {
            "VoIceChange Manager полностью удалён."
        }
        [System.Windows.Forms.MessageBox]::Show(
            $doneMsg,
            "Удаление завершено",
            [System.Windows.Forms.MessageBoxButtons]::OK,
            [System.Windows.Forms.MessageBoxIcon]::Information
        ) | Out-Null
        $script:IsUninstalling = $false
        $Form.Close()
    } catch {
        $script:IsUninstalling = $false
        [System.Windows.Forms.MessageBox]::Show(
            "Ошибка при удалении:`r`n$($_.Exception.Message)",
            "Ошибка",
            [System.Windows.Forms.MessageBoxButtons]::OK,
            [System.Windows.Forms.MessageBoxIcon]::Error
        ) | Out-Null
        $BtnRemove.Enabled = $true
        $BtnCancel.Enabled = $true
    }
})

[void]$Form.ShowDialog()
