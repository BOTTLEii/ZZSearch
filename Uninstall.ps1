#Requires -RunAsAdministrator
param([switch]$RemoveCache)
$ErrorActionPreference = 'Stop'
$name = 'ZZSearchIndex'
$root = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) $name
$cache = Join-Path $root 'Cache'
$exe = Join-Path $root 'ZZIndexService.exe'
$service = Get-CimInstance Win32_Service -Filter "Name='ZZSearchIndex'"
if (!$service -or $service.PathName -ne ('"'+$exe+'"')) { throw 'Unexpected service path.' }
foreach ($folder in $root,$cache) {
    if ((Get-Item -LiteralPath $folder).Attributes -band [IO.FileAttributes]::ReparsePoint) {throw 'Unexpected link.'}
}
Stop-Service -Name $name
sc.exe delete $name
if ($LASTEXITCODE -ne 0) {throw 'Service removal failed.'}
Remove-Item -LiteralPath $exe,(Join-Path $root 'ZZSearch.exe')
if ($RemoveCache) {
    Get-ChildItem -LiteralPath $cache -File | Where-Object Name -Match '^[A-Z]\.(idx|tmp)$' | Remove-Item
    if (!(Get-ChildItem -LiteralPath $cache -Force)) {Remove-Item -LiteralPath $cache}
    if (!(Get-ChildItem -LiteralPath $root -Force)) {Remove-Item -LiteralPath $root}
}
