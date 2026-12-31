#Requires -RunAsAdministrator
param(
    [string] $DllPath,
    [switch] $Uninstall
)

$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitProcess) { throw 'Use 64-bit PowerShell.' }
$directory = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'HyperClix'
$destination = Join-Path $directory 'hyperclix_vcam.dll'
$class = 'HKLM:\SOFTWARE\Classes\CLSID\{E676C947-36D5-44E7-B629-3479146D83EC}'
$server = Join-Path $class 'InprocServer32'
$registered = Get-Item -LiteralPath $server -ErrorAction SilentlyContinue
if ($registered -and $registered.GetValue('') -ne $destination) {
    throw 'A different component already owns this camera class.'
}

if ($Uninstall) {
    if ($registered) {
        Remove-Item -LiteralPath $server
        Remove-Item -LiteralPath $class
        Remove-Item -LiteralPath $destination
    }
    return
}

if (-not $DllPath) { throw 'Specify the path to the built hyperclix_vcam.dll.' }
$dll = Get-Item -LiteralPath $DllPath
if ($dll.Name -ne 'hyperclix_vcam.dll') { throw 'Unexpected camera library name.' }
if (-not (Test-Path -LiteralPath $directory)) {
    New-Item -ItemType Directory -Path $directory | Out-Null
}
Copy-Item -LiteralPath $dll.FullName -Destination $destination -Force
if (-not $registered) { New-Item -Path $server -Force | Out-Null }
Set-Item -LiteralPath $server -Value $destination
New-ItemProperty -LiteralPath $server -Name ThreadingModel -Value 'Both' -PropertyType String -Force | Out-Null
