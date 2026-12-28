param([string]$desktop, [ref]$ExpectedVersion, [string]$Version, [int]$Parts)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path "$PSScriptRoot\..\Convert").Path
$productVersion = [version]'0.0.7.0'
if($Version){
    $productVersion=[version]"$Version.0"
    if($productVersion.ToString(3) -cne $Version -or $productVersion -gt [version]'65534.65534.65534.0' -or
        $productVersion.Minor -gt 65534 -or $productVersion.Build -gt 65534){throw '版本号应为三段数字，例如 0.0.7'}
}
$publisher = 'BOTTLE'
$details = [ordered]@{
    ProductName = 'ZZSearch'
    FileDescription = 'ZZSearch'
    FileVersion = $productVersion.ToString(4)
    ProductVersion = $productVersion.ToString(4)
    CompanyName = $publisher
    LegalCopyright = "Copyright © $((Get-Date).Year) $publisher"
    Comments = '文件搜索、空间分析与格式转换工具'
    InternalName = 'ZZSearch'
    OriginalFilename = 'ZZSearch.exe'
}

function Write-SearchVersion {
    $kits = Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' KitsRoot10
    $rc = Get-ChildItem -Path "$kits\bin\10.*\x64\rc.exe" -File |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
    if (!$rc) { throw '未找到 Windows SDK x64 资源编译器 rc.exe' }

    # 自定义中文版本资源时，需同时保留.NET 默认的 asInvoker 清单。
    Copy-Item -LiteralPath "$env:windir\Microsoft.NET\Framework64\v4.0.30319\default.win32manifest" -Destination $desktop
    Copy-Item -LiteralPath "$PSScriptRoot\ZZSearch.ico" -Destination $desktop
    $numbers = $productVersion.ToString(4).Replace('.', ',')
    $values = foreach ($entry in $details.GetEnumerator()) {
        '        VALUE "{0}", "{1}\0"' -f $entry.Key, $entry.Value
    }
    @"
LANGUAGE 0, 0
1 24 "default.win32manifest"
32512 ICON "ZZSearch.ico"
LANGUAGE 4, 2
1 VERSIONINFO
FILEVERSION $numbers
PRODUCTVERSION $numbers
FILEOS 0x40004
FILETYPE 1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "080404B0"
        BEGIN
$($values -join [Environment]::NewLine)
        VALUE "Author", "$publisher\0"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0804, 1200
    END
END
"@ | Set-Content -LiteralPath "$desktop\SearchVersion.rc" -Encoding unicode
    @"
using System.Reflection;
[assembly: AssemblyVersion("$productVersion")]
[assembly: AssemblyMetadata("Author", "$publisher")]
static partial class Service {
    const string LocalIndexDigest="$((Get-FileHash -LiteralPath "$desktop\zz_file_index.dll" -Algorithm SHA256).Hash)";
    const int ConverterLength=$($converter.Length);
    const int ConverterParts=$Parts;
    const string ConverterDigest="$digest";
}
"@ | Set-Content -LiteralPath "$desktop\SearchVersion.cs" -Encoding utf8
    Push-Location $desktop
    try {
        & $rc.FullName /nologo SearchVersion.rc
        if ($LASTEXITCODE) { throw '搜索窗口版本资源编译失败' }
    } finally { Pop-Location }
}

$buildPath = $env:PATH
$flags = $env:CARGO_ENCODED_RUSTFLAGS
$compilerFlags = $env:CL
Push-Location $root
try {
    if (!(Get-Command cmake -ErrorAction SilentlyContinue)) {
        $vswhere = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
        if (Test-Path -LiteralPath $vswhere) {
            $cmake = & $vswhere -latest -products '*' -find 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe' | Select-Object -First 1
            if ($cmake) { $env:PATH = (Split-Path $cmake) + ';' + $env:PATH }
        }
    }
    $env:CARGO_ENCODED_RUSTFLAGS = '-C','target-feature=+crt-static',"--remap-path-prefix=$env:USERPROFILE=/build","--remap-path-prefix=$root=/convert" -join [char]31
    # 原生编解码器的 __FILE__ 不受 Rust 路径映射影响，另行去掉本机用户目录。
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $env:CL = ($compilerFlags + ' /d1trimfile:"' + $cargoHome + '"').Trim()
    cargo build --locked --offline --release --bin ZZConvert
    if ($LASTEXITCODE) { throw '转换引擎构建失败' }
    $meta = cargo metadata --locked --offline --format-version 1 --filter-platform x86_64-pc-windows-msvc | ConvertFrom-Json
    if ($LASTEXITCODE) { throw '无法读取转换引擎依赖' }
    # 部分 crate 把许可放在上游工作区或原生库目录，补充文本随适配器离线保存。
    $notices = [IO.File]::ReadAllText("$root\Notices.txt")
    $licenses = foreach ($pkg in $meta.packages) {
        if (!$pkg.source) { continue }
        "$($pkg.name) $($pkg.version) $($pkg.license)"
        $files = Get-ChildItem -LiteralPath (Split-Path $pkg.manifest_path) -File -Filter 'license*'
        if (!$files -and $notices -notmatch ("(?m)^(?:[\w -]+(?: \([^)]*\))?, )*" + [regex]::Escape($pkg.name) + "(?:[, |]|\r?$)")) {
            throw "缺少许可文件 $($pkg.name)"
        }
        foreach ($file in $files) { [IO.File]::ReadAllText($file.FullName) }
    }
    $licenses += $notices
    Compress-PortableResource ConvertLicenses ([Text.Encoding]::UTF8.GetBytes($licenses -join [Environment]::NewLine))

    $converter=[IO.File]::ReadAllBytes((Join-Path $meta.target_directory 'release\ZZConvert.exe'))
    $digest=[Convert]::ToBase64String([Security.Cryptography.SHA256]::HashData($converter))
    for($i=0;$i -lt $Parts;$i++){
        $start=[int][Math]::Floor($converter.Length*$i/$Parts)
        $end=[int][Math]::Floor($converter.Length*($i+1)/$Parts)
        Compress-PortableResource "Convert$i" $converter $start ($end-$start)
    }
} finally {
    Pop-Location
    $env:CARGO_ENCODED_RUSTFLAGS = $flags
    $env:CL = $compilerFlags
    $env:PATH = $buildPath
}

Write-SearchVersion
$ExpectedVersion.Value = $details
