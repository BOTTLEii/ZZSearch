#Requires -RunAsAdministrator
$ErrorActionPreference = 'Stop'
$name = 'ZZSearchIndex'
$base = [Environment]::GetFolderPath('ProgramFiles')
$root = Join-Path $base $name
$exe = Join-Path $root 'ZZIndexService.exe'
$cache = Join-Path $root 'Cache'
$image = '"' + $exe + '"'
if (-not [Environment]::Is64BitProcess) { throw 'Use 64-bit PowerShell.' }
if (Get-Service -Name $name -ErrorAction SilentlyContinue) { throw 'Service already exists.' }
if (Test-Path -LiteralPath $root) { throw 'Installation directory already exists.' }
New-Item -ItemType Directory -Path $root -ErrorAction Stop | Out-Null
New-Item -ItemType Directory -Path $cache | Out-Null
icacls.exe $cache /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' '*S-1-5-32-544:(OI)(CI)F'
if ($LASTEXITCODE -ne 0) { throw 'Cache ACL failed.' }
foreach ($file in 'ZZIndexService.exe','ZZSearch.exe') {
    $source = Join-Path $PSScriptRoot $file
    $dest = Join-Path $root $file
    Copy-Item -LiteralPath $source -Destination $dest
    if ((Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $dest).Hash) {throw 'Copy check failed.'}
}
New-Service -Name $name -BinaryPathName $image -DisplayName 'ZZSearch File Index' -Description 'Local NTFS filename search for ZZSearch' -StartupType Automatic | Out-Null
Start-Service -Name $name
Get-Service -Name $name
