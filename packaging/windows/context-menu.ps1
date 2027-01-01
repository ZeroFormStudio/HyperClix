# Registers or removes the HyperClix Windows File Explorer context menu
# (both classic Windows 10/11 and modern Windows 11 top-level menus).
# Run from an elevated 64-bit PowerShell prompt to register the unsigned
# Windows 11 sparse package without requiring Developer Mode.
param(
    [string] $AppDir = $PSScriptRoot,
    [switch] $Uninstall
)

$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitProcess) { throw 'Use 64-bit PowerShell.' }

$clsid = '{8f4b5c2e-6a1d-4e9b-b3c7-2d9e4f1a8c50}'
$clsidKey = "HKCU:\Software\Classes\CLSID\$clsid"
$inprocKey = Join-Path $clsidKey 'InprocServer32'
$shellKey = 'HKCU:\Software\Classes\*\shell\HyperClixSend'
$pkgName = 'ZeroForm.HyperClix.Shell'

if ($Uninstall) {
    if (Test-Path -LiteralPath $shellKey) {
        Remove-Item -LiteralPath $shellKey -Recurse -Force
    }
    if (Test-Path -LiteralPath $clsidKey) {
        Remove-Item -LiteralPath $clsidKey -Recurse -Force
    }
    Get-AppxPackage -Name $pkgName -ErrorAction SilentlyContinue | Remove-AppxPackage
    Write-Host 'HyperClix context menu removed.'
    return
}

$resolvedDir = (Resolve-Path -LiteralPath $AppDir).Path
$dll = Join-Path $resolvedDir 'hyperclix_shell.dll'
if (-not (Test-Path -LiteralPath $dll)) {
    $devDll = Join-Path $resolvedDir 'examples\hyperclix_shell.dll'
    if (Test-Path -LiteralPath $devDll) {
        $dll = $devDll
        $resolvedDir = Split-Path -Parent $dll
    } else {
        throw "hyperclix_shell.dll not found under $AppDir."
    }
}

# 1. Classic context menu (Windows 10 and Windows 11 "Show more options" / classic mode)
New-Item -Path $inprocKey -Force | Out-Null
Set-Item -LiteralPath $clsidKey -Value 'HyperClix Send To'
Set-Item -LiteralPath $inprocKey -Value $dll
New-ItemProperty -LiteralPath $inprocKey -Name ThreadingModel -Value 'Apartment' -PropertyType String -Force | Out-Null

New-Item -Path $shellKey -Force | Out-Null
New-ItemProperty -LiteralPath $shellKey -Name ExplorerCommandHandler -Value $clsid -PropertyType String -Force | Out-Null
New-ItemProperty -LiteralPath $shellKey -Name MultiSelectModel -Value 'Player' -PropertyType String -Force | Out-Null

# 2. Modern Windows 11 top-level context menu (sparse package)
$build = [int](Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion' 'CurrentBuildNumber')
if ($build -ge 22000) {
    $msix = Join-Path $resolvedDir 'hyperclix_shell.msix'
    if (Test-Path -LiteralPath $msix) {
        Add-AppxPackage -Path $msix -ExternalLocation $resolvedDir -AllowUnsigned -ForceUpdateFromAnyVersion
        Write-Host 'Registered HyperClix classic and Windows 11 modern context menus.'
    } else {
        $manifest = Join-Path $env:LOCALAPPDATA 'zeroform\hyperclix\cache\shell-package\AppxManifest.xml'
        if (Test-Path -LiteralPath $manifest) {
            Add-AppxPackage -Register $manifest -ExternalLocation $resolvedDir -AllowUnsigned -ForceUpdateFromAnyVersion
            Write-Host 'Registered HyperClix classic and Windows 11 modern context menus.'
        } else {
            Write-Warning 'Classic menu registered. Build or place hyperclix_shell.msix beside hyperclix_shell.dll (or toggle once in HyperClix Settings) for the Windows 11 modern menu.'
        }
    }
} else {
    Write-Host 'Registered HyperClix classic context menu.'
}
