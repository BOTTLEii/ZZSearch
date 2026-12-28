param([switch]$Standalone,[switch]$IsolatedTest,[string]$Version,
    [string]$Repository,[string]$PublicKey,[string]$OutputDirectory)
$ErrorActionPreference='Stop'
if($OutputDirectory){$OutputDirectory=[IO.Path]::GetFullPath($OutputDirectory,$PWD.Path)}
if($Repository -or $PublicKey){
    if($Repository -cnotmatch '\A[a-zA-Z0-9-]+/[a-zA-Z0-9_.-]+\z' -or $Repository.Split('/')[1] -in '.', '..'){
        throw '更新仓库应为 owner/repository'
    }
    if([Convert]::FromBase64String($PublicKey).Length -ne 384){throw '需要 RSA-3072 公钥模数'}
}
$fw=Join-Path $env:windir 'Microsoft.NET\Framework64\v4.0.30319'
Push-Location $PSScriptRoot
try {
    $build=@('/out:..\ZZSearchWindow.exe')
    if($Standalone -or $IsolatedTest){
        $manifest='..\Engine\Cargo.toml'
        $meta=cargo metadata --format-version 1 --locked --offline --manifest-path $manifest | ConvertFrom-Json
        if($LASTEXITCODE){throw 'Cargo metadata failed.'}
        $original=$env:CARGO_ENCODED_RUSTFLAGS
        try{
            $repo=(Resolve-Path ..).Path
            $env:CARGO_ENCODED_RUSTFLAGS='-C','target-feature=+crt-static',"--remap-path-prefix=$env:USERPROFILE=/build","--remap-path-prefix=$repo=/project" -join [char]31
            $features=if($IsolatedTest){@('--features','isolated-test')}else{@()}
            cargo build @features --locked --offline --profile portable --manifest-path $manifest --bin ZZIndexService
            if($LASTEXITCODE){throw 'Portable index build failed.'}
            cargo rustc @features --features in-process --locked --offline --profile portable --manifest-path $manifest --lib --crate-type cdylib
            if($LASTEXITCODE){throw 'In-process index build failed.'}
        }finally{$env:CARGO_ENCODED_RUSTFLAGS=$original}
        $dir=Join-Path $meta.target_directory 'portable'
        function Compress-PortableResource([string]$Name,[byte[]]$Bytes,[int]$Start=0,[int]$Count=$Bytes.Length){
            $out=[IO.File]::Create((Join-Path $dir "$Name.gz"))
            try{
                $gz=[IO.Compression.GZipStream]::new($out,[IO.Compression.CompressionLevel]::SmallestSize)
                try{$gz.Write($Bytes,$Start,$Count)}finally{$gz.Dispose()}
            }finally{$out.Dispose()}
        }
        Compress-PortableResource 'Index' ([IO.File]::ReadAllBytes((Join-Path $dir 'ZZIndexService.exe')))
        $library=Join-Path $dir 'zz_file_index.dll'
        Compress-PortableResource 'LocalIndex' ([IO.File]::ReadAllBytes($library))
        $licenses=foreach($pkg in $meta.packages){
            if($pkg.name -eq 'zz_file_index'){continue}
            $path=Split-Path $pkg.manifest_path
            "$($pkg.name) $($pkg.version) $($pkg.license)"
            $license=if($pkg.name -eq 'pinyin'){'LICENSE'}else{'LICENSE-MIT'}
            [IO.File]::ReadAllText((Join-Path $path $license))
            if(Test-Path -LiteralPath (Join-Path $path 'LICENSE-UNICODE')){
                [IO.File]::ReadAllText((Join-Path $path 'LICENSE-UNICODE'))
            }
        }
        $licenses+=[IO.File]::ReadAllText((Join-Path $repo 'LICENSE'))
        $rust=Join-Path (rustc --print sysroot) 'share\doc\rust'
        $licenses+=[IO.File]::ReadAllText((Join-Path $rust 'COPYRIGHT-library.html'))
        Compress-PortableResource 'Licenses' ([Text.Encoding]::UTF8.GetBytes($licenses -join [Environment]::NewLine))
        [void][IO.Directory]::CreateDirectory((Join-Path $repo 'Packages'))
        $output=if($IsolatedTest){"$dir\ZZSearchCheck.exe"}else{"$repo\Packages\ZZSearch.exe"}
        if($OutputDirectory){
            [void][IO.Directory]::CreateDirectory($OutputDirectory)
            $output=Join-Path $OutputDirectory ([IO.Path]::GetFileName($output))
        }
        $stage=Join-Path $dir 'staging'
        [void][IO.Directory]::CreateDirectory($stage)
        $candidate=Join-Path $stage ([IO.Path]::GetFileName($output))
        $build=@("/out:$candidate",'/define:PORTABLE','/main:Service','Portable.cs','ServiceSetup.cs',
            '/reference:System.ServiceProcess.dll',
            "/resource:$dir\Index.gz,Index.gz","/resource:$dir\LocalIndex.gz,LocalIndex.gz","/resource:$dir\Licenses.gz,Licenses.gz")
        $expectedVersion=$null
        $parts=4
        & "$PSScriptRoot\BuildConvert.ps1" $dir ([ref]$expectedVersion) $Version $parts
        @{repository=$Repository;publicKey=$PublicKey} | ConvertTo-Json -Compress |
            Set-Content -LiteralPath "$dir\Update.json" -Encoding utf8NoBOM
        $build+=@('Update.cs',"/resource:$dir\Update.json,Update.json")
        $build+=@("$dir\SearchVersion.cs","/win32res:$dir\SearchVersion.res",'ConvertPanel.cs',
            '/resource:ConvertPanel.xaml,ConvertPanel.xaml','/resource:..\Convert\Engine\Formats.txt,Formats.txt',
            "/resource:$dir\ConvertLicenses.gz,ConvertLicenses.gz")
        for($i=0;$i -lt $parts;$i++){$build+="/resource:$dir\Convert$i.gz,Convert$i.gz"}
        if($IsolatedTest){$build+='ConvertCheck.cs','/define:ISOLATED_TEST','..\EverythingStudy\LocationStress.cs'}
    }
    if(!$Standalone -and !$IsolatedTest){$build+='/win32icon:ZZSearch.ico','..\EverythingStudy\LocationStress.cs'}
    $build+='/resource:ZZSearch.ico,ZZSearch.ico'
    $build+=@('Diagnostics.cs','Space.cs','SpaceMap.cs','SpaceCheck.cs','/resource:Space.xaml,Space.xaml','Dialogs.cs','/resource:Dialog.xaml,Dialog.xaml')
    $build+='PreviewCheck.cs','FilePreview.cs','/reference:System.IO.Compression.dll','/reference:System.Xml.Linq.dll'
    $kits=Get-ItemPropertyValue 'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots' KitsRoot10 -ErrorAction SilentlyContinue
    if($kits -and !$Standalone -and !$IsolatedTest){
        $metadata=Get-ChildItem "$kits\UnionMetadata\10.*\Windows.winmd" -File -ErrorAction SilentlyContinue |
            Sort-Object { [version]$_.Directory.Name } -Descending | Select-Object -First 1
        if($metadata){$build+='/define:PDF_PREVIEW','/reference:System.Runtime.dll','/reference:System.Runtime.WindowsRuntime.dll',"/reference:$($metadata.FullName)"}
    }
    & "$fw\csc.exe" /nologo /codepage:65001 /target:winexe /platform:x64 /optimize+ @build /resource:Search.xaml,Search.xaml "/reference:$fw\WPF\WindowsBase.dll" "/reference:$fw\WPF\PresentationFramework.dll" "/reference:$fw\WPF\PresentationCore.dll" /reference:System.Xaml.dll /reference:System.Runtime.Serialization.dll /reference:System.Drawing.dll /reference:System.Windows.Forms.dll Search.cs Interaction.cs FileActions.cs Locations.cs Sidebar.cs
    if ($LASTEXITCODE) {throw "Build failed."}
    if($Standalone -or $IsolatedTest){
        # 校验通过后再覆盖交付文件，保留上一次成功构建的版本。
        $info=[Diagnostics.FileVersionInfo]::GetVersionInfo($candidate)
        foreach($entry in $expectedVersion.GetEnumerator()){
            $actual=$info.($entry.Key)
            if($actual -cne $entry.Value){
                throw "搜索窗口属性不一致 $($entry.Key)，预期「$($entry.Value)」，实际「$actual」"
            }
        }
        # 摘要覆盖编译器输出的全部字节。发布者签名和外部文件摘要必须在此之后生成。
        $stream=[IO.File]::Open($candidate,'Open','ReadWrite','None')
        try{
            $digest=[Security.Cryptography.SHA256]::HashData($stream)
            $stream.Write($digest,0,$digest.Length)
        }finally{$stream.Dispose()}
        $probe=Start-Process -FilePath $candidate -ArgumentList '--verify-integrity' -WindowStyle Hidden -Wait -PassThru
        if($probe.ExitCode -ne 0){throw "单文件版完整性校验失败 $($probe.ExitCode)"}
        Copy-Item -LiteralPath $candidate -Destination $output -Force
    }
} finally {Pop-Location}
