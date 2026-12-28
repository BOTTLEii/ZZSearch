#requires -Version 7.4
$ErrorActionPreference='Stop'
$root=Join-Path $PSScriptRoot '..\Packages\UpdateCheck'
[void][IO.Directory]::CreateDirectory($root)
$root=(Resolve-Path $root).Path
$fw=Join-Path $env:windir 'Microsoft.NET\Framework64\v4.0.30319'
$rsa=[Security.Cryptography.RSA]::Create(3072)
try{
    $repo='example/ZZSearch-Releases'
    @{repository=$repo;publicKey=[Convert]::ToBase64String($rsa.ExportParameters($false).Modulus)} |
        ConvertTo-Json | Set-Content "$root\Update.json" -Encoding utf8NoBOM
    foreach($version in '0.0.9','0.0.10'){
        @"
using System.IO;
using System.Reflection;
[assembly: AssemblyVersion("$version.0")]
[assembly: AssemblyInformationalVersion("$version.0")]
class Check {
    static int Main(string[] args){
        if(args.Length==0){File.WriteAllText("restart", "$version");return 0;}
        if(args[0]=="--apply-update")return SearchUpdate.Apply(args);
        if(args[0]!="--updated" || File.Exists("fail"))return 2;
        SearchUpdate.Started();
        return 0;
    }
}
"@ | Set-Content "$root\Check.cs"
        & "$fw\csc.exe" /nologo /codepage:65001 /define:ISOLATED_TEST "/out:$root\$version.exe" /reference:System.Runtime.Serialization.dll /reference:System.Windows.Forms.dll "/reference:$fw\WPF\PresentationFramework.dll" "/resource:$root\Update.json,Update.json" "$root\Check.cs" "$PSScriptRoot\Update.cs"
        if($LASTEXITCODE){throw '更新测试构建失败'}
    }
    foreach($case in 'success','rollback','corrupt','downgrade'){
        $dir=Join-Path $root $case
        $stage=Join-Path $dir ('.ZZSearch-'+[guid]::NewGuid().ToString('N'))
        [void][IO.Directory]::CreateDirectory($stage)
        $old,$new=if($case -eq 'downgrade'){'0.0.10','0.0.9'}else{'0.0.9','0.0.10'}
        $target="$dir\ZZSearch.exe"
        Copy-Item "$root\$old.exe" $target -Force
        Copy-Item $target "$stage\ZZSearch.exe"
        Copy-Item "$root\$new.exe" "$stage\download.tmp"
        if($case -eq 'rollback'){
            [IO.File]::WriteAllText("$dir\fail",'1')
            [IO.File]::WriteAllText("$dir\restart",'')
        }
        $manifest=@{
            name='ZZSearch';version=$new;platform='windows-x64';channel='stable';changelog=@('更新测试')
            url="https://github.com/$repo/releases/download/v$new/ZZSearch.exe"
            size=(Get-Item "$stage\download.tmp").Length
            sha256=(Get-FileHash "$stage\download.tmp").Hash
        } | ConvertTo-Json
        $bytes=[Text.Encoding]::UTF8.GetBytes($manifest)
        [IO.File]::WriteAllBytes("$stage\latest.json",$bytes)
        [IO.File]::WriteAllBytes("$stage\latest.json.sig",$rsa.SignData($bytes,[Security.Cryptography.HashAlgorithmName]::SHA256,[Security.Cryptography.RSASignaturePadding]::Pkcs1))
        if($case -eq 'corrupt'){[IO.File]::AppendAllText("$stage\download.tmp",'x')}
        $process=Start-Process "$stage\ZZSearch.exe" -ArgumentList '--apply-update 2147483647' -WindowStyle Hidden -Wait -PassThru
        $expected=if($case -eq 'success'){$new}else{$old}
        if($process.ExitCode -ne [int]($case -ne 'success') -or (Get-FileHash $target).Hash -ne (Get-FileHash "$root\$expected.exe").Hash -or
           ($case -eq 'rollback' -and [IO.File]::ReadAllText("$dir\restart") -ne $old)){
            throw "更新回归失败：$case"
        }
        foreach($file in 'ZZSearch.exe','latest.json','latest.json.sig','download.tmp'){
            [IO.File]::Delete((Join-Path $stage $file))
        }
        [IO.Directory]::Delete($stage)
        Write-Host "更新回归通过：$case"
    }
}finally{$rsa.Dispose()}
