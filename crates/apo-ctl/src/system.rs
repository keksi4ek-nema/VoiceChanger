use std::fs;
use std::path::Path;
use std::process::Command;

use crate::constants::{CERT_EXPORT_PATH, INSTALL_DIR, INSTALLED_DLL_PATH, IPC_DIR, LOGS_DIR};

fn run_powershell(script: &str) -> Result<String, String> {
    let output = Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .map_err(|e| format!("Не удалось запустить PowerShell: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if !output.status.success() {
        return Err(format!(
            "Ошибка PowerShell (код {:?}):\nSTDOUT: {}\nSTDERR: {}",
            output.status.code(),
            stdout,
            stderr
        ));
    }

    Ok(stdout)
}

fn run_icacls(args: &[&str]) -> Result<(), String> {
    let output = Command::new("icacls")
        .args(args)
        .output()
        .map_err(|e| format!("Не удалось запустить icacls: {}", e))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!("icacls завершился с ошибкой: {}", err));
    }
    Ok(())
}

/// Настраивает права на каталоги ProgramData\VoIceChange:
/// - INSTALL_DIR: Read+Execute для LOCAL SERVICE (*S-1-5-19) и Users (*S-1-5-32-545)
/// - IPC_DIR & LOGS_DIR: Modify для LOCAL SERVICE и Users (общий file-backed Shared Memory и лог)
pub fn configure_directory_permissions() -> Result<(), String> {
    fs::create_dir_all(INSTALL_DIR).map_err(|e| e.to_string())?;
    fs::create_dir_all(IPC_DIR).map_err(|e| e.to_string())?;
    fs::create_dir_all(LOGS_DIR).map_err(|e| e.to_string())?;

    run_icacls(&[INSTALL_DIR, "/grant", "*S-1-5-19:(OI)(CI)RX", "/T", "/Q"])?;
    run_icacls(&[IPC_DIR, "/grant", "*S-1-5-19:(OI)(CI)M", "/T", "/Q"])?;
    run_icacls(&[IPC_DIR, "/grant", "*S-1-5-32-545:(OI)(CI)M", "/T", "/Q"])?;
    run_icacls(&[LOGS_DIR, "/grant", "*S-1-5-19:(OI)(CI)M", "/T", "/Q"])?;
    run_icacls(&[LOGS_DIR, "/grant", "*S-1-5-32-545:(OI)(CI)M", "/T", "/Q"])?;
    Ok(())
}

pub fn sign_installed_dll() -> Result<String, String> {
    if !Path::new(INSTALLED_DLL_PATH).exists() {
        return Err(format!("DLL не найдена: {}", INSTALLED_DLL_PATH));
    }

    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
$subject = 'CN=VoIceChange Local APO'
$cert = Get-ChildItem Cert:\LocalMachine\My | Where-Object {{ $_.Subject -eq $subject -and $_.HasPrivateKey }} | Select-Object -First 1
if (-not $cert) {{
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $subject -CertStoreLocation Cert:\LocalMachine\My -NotAfter (Get-Date).AddYears(5)
}}
Export-Certificate -Cert $cert -FilePath '{cer}' -Force | Out-Null

$rootExists = Get-ChildItem Cert:\LocalMachine\Root | Where-Object {{ $_.Thumbprint -eq $cert.Thumbprint }}
if (-not $rootExists) {{
    Import-Certificate -FilePath '{cer}' -CertStoreLocation Cert:\LocalMachine\Root | Out-Null
}}
$pubExists = Get-ChildItem Cert:\LocalMachine\TrustedPublisher | Where-Object {{ $_.Thumbprint -eq $cert.Thumbprint }}
if (-not $pubExists) {{
    Import-Certificate -FilePath '{cer}' -CertStoreLocation Cert:\LocalMachine\TrustedPublisher | Out-Null
}}

$sig = Set-AuthenticodeSignature -FilePath '{dll}' -Certificate $cert -HashAlgorithm SHA256
if ($sig.Status -ne 'Valid') {{
    throw "Подпись DLL не прошла проверку: $($sig.Status) - $($sig.StatusMessage)"
}}
Write-Output "$($sig.Status) ($($cert.Thumbprint))"
"#,
        cer = CERT_EXPORT_PATH,
        dll = INSTALLED_DLL_PATH
    );

    run_powershell(&script)
}

pub fn check_dll_signature() -> String {
    if !Path::new(INSTALLED_DLL_PATH).exists() {
        return "DLL не установлена".to_string();
    }
    let script = format!(
        "(Get-AuthenticodeSignature '{}').Status.ToString()",
        INSTALLED_DLL_PATH
    );
    run_powershell(&script).unwrap_or_else(|e| format!("Ошибка проверки: {}", e))
}

pub fn take_registry_key_ownership(subkey_under_hklm: &str) -> Result<(), String> {
    let escaped = subkey_under_hklm.replace('\'', "''");
    let script = format!(
        r#"
$ErrorActionPreference = 'Stop'
$code = @"
using System;
using System.Runtime.InteropServices;
public class PrivHelper {{
    [DllImport("advapi32.dll", ExactSpelling=true, SetLastError=true)]
    static extern bool OpenProcessToken(IntPtr h, int acc, ref IntPtr phtok);
    [DllImport("kernel32.dll", ExactSpelling=true)]
    static extern IntPtr GetCurrentProcess();
    [DllImport("advapi32.dll", SetLastError=true)]
    static extern bool LookupPrivilegeValue(string host, string name, ref long pluid);
    [DllImport("advapi32.dll", ExactSpelling=true, SetLastError=true)]
    static extern bool AdjustTokenPrivileges(IntPtr htok, bool disall, ref TokPriv1Luid newst, int len, IntPtr prev, IntPtr relen);
    [StructLayout(LayoutKind.Sequential, Pack=1)]
    struct TokPriv1Luid {{ public int Count; public long Luid; public int Attr; }}
    public static void Enable(string priv) {{
        IntPtr htok = IntPtr.Zero;
        OpenProcessToken(GetCurrentProcess(), 0x28, ref htok);
        TokPriv1Luid tp = new TokPriv1Luid {{ Count = 1, Attr = 2 }};
        LookupPrivilegeValue(null, priv, ref tp.Luid);
        AdjustTokenPrivileges(htok, false, ref tp, 0, IntPtr.Zero, IntPtr.Zero);
    }}
}}
"@
Add-Type -TypeDefinition $code -Language CSharp
[PrivHelper]::Enable("SeTakeOwnershipPrivilege")
[PrivHelper]::Enable("SeRestorePrivilege")

$adminSid = New-Object System.Security.Principal.SecurityIdentifier("S-1-5-32-544")
$keyPath = '{key}'

$key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey(
    $keyPath,
    [Microsoft.Win32.RegistryKeyPermissionCheck]::ReadWriteSubTree,
    [System.Security.AccessControl.RegistryRights]::TakeOwnership
)
if ($null -eq $key) {{
    throw "Ключ реестра не найден: HKLM\$keyPath"
}}
$acl = $key.GetAccessControl([System.Security.AccessControl.AccessControlSections]::None)
$acl.SetOwner($adminSid)
$key.SetAccessControl($acl)
$key.Close()

$key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey(
    $keyPath,
    [Microsoft.Win32.RegistryKeyPermissionCheck]::ReadWriteSubTree,
    [System.Security.AccessControl.RegistryRights]::ChangePermissions
)
$acl = $key.GetAccessControl()
$rule = New-Object System.Security.AccessControl.RegistryAccessRule(
    $adminSid,
    [System.Security.AccessControl.RegistryRights]::FullControl,
    [System.Security.AccessControl.InheritanceFlags]::ContainerInherit,
    [System.Security.AccessControl.PropagationFlags]::None,
    [System.Security.AccessControl.AccessControlType]::Allow
)
$acl.AddAccessRule($rule)
$key.SetAccessControl($acl)
$key.Close()
"#,
        key = escaped
    );

    run_powershell(&script).map(|_| ())
}

pub fn stop_audio_services() -> Result<(), String> {
    run_powershell("Stop-Service -Name Audiosrv -Force -ErrorAction SilentlyContinue").map(|_| ())
}

/// Перезапускает обе службы звука: AudioEndpointBuilder (перечитывает FxProperties) и Audiosrv.
pub fn restart_audio_services() -> Result<(), String> {
    let script = r#"
Stop-Service -Name Audiosrv -Force -ErrorAction SilentlyContinue
Restart-Service -Name AudioEndpointBuilder -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 500
Start-Service -Name Audiosrv -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 1000
"#;
    run_powershell(script).map(|_| ())
}

/// Проверяет, запущен ли audiodg.exe (и загружена ли DLL, если хватает прав).
pub fn check_audiodg_status() -> String {
    let script = r#"
$p = Get-Process -Name audiodg -ErrorAction SilentlyContinue
if (-not $p) {
    Write-Output "audiodg.exe сейчас не запущен (запускается при открытии микрофона/звука)"
} else {
    try {
        $mods = $p.Modules | Where-Object { $_.ModuleName -like '*voicechange*' }
        if ($mods) {
            Write-Output "audiodg.exe (PID $($p.Id)): voicechange_apo.dll ЗАГРУЖЕНА!"
        } else {
            Write-Output "audiodg.exe (PID $($p.Id)): voicechange_apo.dll НЕ найдена в списке модулей"
        }
    } catch {
        Write-Output "audiodg.exe запущен (PID $($p.Id)), для просмотра модулей нужны права Администратора — смотри лог ниже"
    }
}
"#;
    run_powershell(script).unwrap_or_else(|e| format!("Не удалось проверить audiodg.exe: {}", e))
}
