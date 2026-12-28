#requires -Version 7.4
[CmdletBinding(DefaultParameterSetName='Release')]
param(
    [Parameter(Mandatory,ParameterSetName='Init')][switch]$InitKey,
    [Parameter(Mandatory,ParameterSetName='Beta')][ValidateRange(1,65534)][int]$Beta,
    [Parameter(Mandatory,ParameterSetName='Beta')]
    [Parameter(Mandatory,ParameterSetName='Release')][version]$Version,
    [Parameter(ParameterSetName='Release')][switch]$DryRun,
    [Parameter(ParameterSetName='Release')][switch]$Draft,
    [Parameter(ParameterSetName='Release')][string[]]$Notes,
    [string]$Repository,
    [string]$KeyPath=(Join-Path $HOME '.zzsearch\release.private.pem')
)
$ErrorActionPreference='Stop'
function Invoke-ReleaseCheck([string]$File,[string[]]$Arguments,[int]$Expected=0){
    $process=Start-Process -FilePath $File -ArgumentList $Arguments -WorkingDirectory (Split-Path $File) -WindowStyle Hidden -PassThru -Wait
    if($process.ExitCode -ne $Expected){throw "客户端验证失败：$Arguments，退出码 $($process.ExitCode)"}
}

# 预发布包只在本地生成，不读取发布配置、签名密钥或 GitHub 凭据。
if($PSCmdlet.ParameterSetName -eq 'Beta'){
    if($Version.Build -lt 0 -or $Version.Revision -ge 0){throw '请指定三段版本号，例如 0.0.7'}
    $tag="v$Version-beta.$Beta"
    $dir=Join-Path $PSScriptRoot "Packages\Beta\$tag"
    if(Test-Path -LiteralPath $dir){throw "已存在 $dir，请先核对旧包或递增 Beta 序号"}
    $checks=Join-Path $PSScriptRoot "Packages\BetaChecks\$tag"
    $build=Join-Path $PSScriptRoot 'DesktopSearch\Build.ps1'
    & $build -Standalone -Version $Version -OutputDirectory $checks
    $exe=Join-Path $checks 'ZZSearch.exe'
    Invoke-ReleaseCheck $exe '--self-test'
    # 仅损坏测试副本，覆盖正文、摘要、截断与尾部追加。失败时禁止生成发布目录。
    $bad=Join-Path $checks 'Damaged.exe'
    foreach($case in 'body','digest','truncate','append'){
        $bytes=[IO.File]::ReadAllBytes($exe)
        switch($case){
            'body' {$bytes[80]=$bytes[80] -bxor 1}
            'digest' {$bytes[-1]=$bytes[-1] -bxor 1}
            'truncate' {[Array]::Resize([ref]$bytes,($bytes.Length-1))}
            'append' {[Array]::Resize([ref]$bytes,($bytes.Length+1))}
        }
        [IO.File]::WriteAllBytes($bad,$bytes)
        Invoke-ReleaseCheck $bad '--verify-integrity' 3
        if($case -eq 'body'){Invoke-ReleaseCheck $bad '--self-test' 3}
        Write-Host "已拒绝损坏副本 $case"
    }
    & $build -IsolatedTest -Version $Version -OutputDirectory $checks
    $check=Join-Path $checks 'ZZSearchCheck.exe'
    Invoke-ReleaseCheck $check @('--self-test','--instance-check')
    Invoke-ReleaseCheck $check @('--self-test','--safety-check')
    Invoke-ReleaseCheck $check @('--self-test','--access-check')
    Invoke-ReleaseCheck $check @('--self-test','--space-check','--space-matrix')
    $hash=(Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash.ToLowerInvariant()
    [void](New-Item -ItemType Directory -Path $dir -ErrorAction Stop)
    Copy-Item -LiteralPath $exe -Destination $dir
    $notes=Get-Content -LiteralPath "$PSScriptRoot\CHANGELOG.md" -Raw -Encoding utf8
    $section=[regex]::Match($notes,"(?ms)^## $([regex]::Escape($tag))\r?\n(.*?)(?=^## |\z)")
    $text=if($section.Success){$section.Groups[1].Value.Trim()}else{"ZZSearch $tag"}
    "$text`n`n**ZZSearch.exe SHA-256** ``$hash``" | Set-Content -LiteralPath "$checks\ReleaseNotes.md" -Encoding utf8NoBOM
    Write-Host "发布说明：$checks\ReleaseNotes.md"
    Write-Host "本地预发布检查通过：$dir"
    return
}
$configPath=Join-Path $PSScriptRoot 'Publish.local.json'
$config=if(Test-Path -LiteralPath $configPath){Get-Content -Raw -LiteralPath $configPath | ConvertFrom-Json}
if(!$Repository){$Repository=$config.repository}
$temporary=$DryRun -and !$config
if($temporary -and !$Repository){$Repository='example/ZZSearch-Releases'}
if($Repository -cnotmatch '\A[a-zA-Z0-9-]+/[a-zA-Z0-9_.-]+\z' -or $Repository.Split('/')[1] -in '.', '..'){
    throw '请指定 -Repository owner/repository'
}
if($config -and !$PSBoundParameters.ContainsKey('KeyPath')){$KeyPath=$config.keyPath}
$KeyPath=[IO.Path]::GetFullPath($KeyPath,$PWD.Path)
if($KeyPath.StartsWith($PSScriptRoot+'\',[StringComparison]::OrdinalIgnoreCase)){throw '签名私钥应保存在项目目录之外'}
if($InitKey -and ($config -or (Test-Path -LiteralPath $KeyPath))){throw '本地配置或密钥已存在，不覆盖已有密钥'}
if(!$InitKey){
    if($Version.Build -lt 0 -or $Version.Revision -ge 0){throw '请指定三段版本号，例如 0.0.7'}
    if(!$temporary -and !$config){throw '请先运行 -InitKey 初始化签名配置'}
    if(!$Notes){$Notes=@("ZZSearch v$Version")}
    if(!$Notes -or ($Notes -join ' ').Length -gt 4000){throw '请提供不超过 4000 字的更新说明'}
    if(!$DryRun){
        if(!$env:GH_TOKEN){throw '请通过环境变量 GH_TOKEN 提供仅限发布仓库的令牌'}
        $changes=git -C $PSScriptRoot status --porcelain
        if($LASTEXITCODE -or $changes){throw '正式发布需要干净的 Git 工作区'}
        $api="https://api.github.com/repos/$Repository"
        $headers=@{Authorization="Bearer $env:GH_TOKEN";Accept='application/vnd.github+json'}
        $repo=Invoke-RestMethod "$api" -Headers $headers -MaximumRedirection 0
        if($repo.private -or !$repo.default_branch -or $repo.full_name -ne $Repository){throw '需要初始化过的公开发布仓库'}
        $page=1
        do{
            $releases=Invoke-RestMethod "$api/releases?per_page=100&page=$page" -Headers $headers -MaximumRedirection 0
            foreach($item in $releases){
                if($item.tag_name -eq "v$Version"){throw "v$Version 已经存在，请检查已发布版本和草稿"}
                if(!$item.draft -and !$item.prerelease -and $item.tag_name -match '^v(\d+\.\d+\.\d+)$' -and [version]$Matches[1] -ge $Version){
                    throw "发布版本必须高于 $($item.tag_name)"
                }
            }
            $page++
        }while($releases.Count -eq 100)
    }
}

$rsa=[Security.Cryptography.RSA]::Create(3072)
try{
    if(!$temporary){
        $password=Read-Host '发布私钥密码' -MaskInput
        try{
            if($InitKey){
                if($password.Length -lt 12 -or $password -cne (Read-Host '再次输入密码' -MaskInput)){throw '需要两次输入相同的密码，至少 12 位'}
                $pbe=[Security.Cryptography.PbeParameters]::new('Aes256Cbc',[Security.Cryptography.HashAlgorithmName]::SHA256,600000)
                $pem=$rsa.ExportEncryptedPkcs8PrivateKeyPem($password,$pbe)
                [void][IO.Directory]::CreateDirectory((Split-Path $KeyPath))
                $stream=[IO.File]::Open($KeyPath,'CreateNew','Write','None')
                try{$stream.Write([Text.Encoding]::ASCII.GetBytes($pem))}finally{$stream.Dispose()}
            }else{
                $rsa.ImportFromEncryptedPem([IO.File]::ReadAllText($KeyPath),$password)
            }
        }finally{$password=$null}
    }
    $key=$rsa.ExportParameters($false)
    $publicKey=[Convert]::ToBase64String($key.Modulus)
    if($InitKey){
        @{repository=$Repository;keyPath=$KeyPath;publicKey=$publicKey} | ConvertTo-Json | Set-Content -LiteralPath $configPath -Encoding utf8NoBOM
        Write-Host "已创建 $configPath，请离线备份配置、加密私钥和密码。"
        return
    }
    if(!$temporary -and $publicKey -cne $config.publicKey){throw '私钥与已固定的更新公钥不符'}
    $mode=if($DryRun){'DryRun'}else{'Release'}
    $dir=Join-Path $PSScriptRoot "Packages\$mode\v$Version"
    $build=Join-Path $PSScriptRoot 'DesktopSearch\Build.ps1'
    $options=@{Version=$Version.ToString();Repository=$Repository;PublicKey=$publicKey;OutputDirectory=$dir}
    & $build -Standalone @options
    $exe=Join-Path $dir 'ZZSearch.exe'
    $manifest=Join-Path $dir 'latest.json'
    $data=[ordered]@{
        name='ZZSearch';version=$Version.ToString();channel='stable';platform='windows-x64'
        releaseDate=[DateTime]::UtcNow.ToString('yyyy-MM-dd')
        size=(Get-Item -LiteralPath $exe).Length
        sha256=(Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
        url="https://github.com/$Repository/releases/download/v$Version/ZZSearch.exe"
        changelog=[string[]]$Notes
    }
    $json=[Text.Encoding]::UTF8.GetBytes(($data | ConvertTo-Json))
    [IO.File]::WriteAllBytes($manifest,$json)
    $sig=$rsa.SignData($json,[Security.Cryptography.HashAlgorithmName]::SHA256,[Security.Cryptography.RSASignaturePadding]::Pkcs1)
    [IO.File]::WriteAllBytes("$manifest.sig",$sig)
    Invoke-ReleaseCheck $exe '--verify-release'
    # 用真实客户端同时验证拒绝篡改的路径，随后恢复并再次验证交付内容。
    try{
        [IO.File]::AppendAllText($manifest,' ')
        Invoke-ReleaseCheck $exe '--verify-release' 1
    }finally{[IO.File]::WriteAllBytes($manifest,$json)}
    Invoke-ReleaseCheck $exe '--verify-release'
}finally{$rsa.Dispose()}
& "$PSScriptRoot\DesktopSearch\UpdateCheck.ps1"
if($DryRun){
    if($temporary){Write-Warning '当前为一次性测试密钥，生成的程序不可作为正式更新入口。'}
    Write-Host "离线演练通过：$dir"
    return
}
& $build -IsolatedTest -Version $Version -OutputDirectory "$dir\checks"
$check=Join-Path $dir 'checks\ZZSearchCheck.exe'
Invoke-ReleaseCheck $check @('--self-test','--instance-check')
Invoke-ReleaseCheck $check @('--self-test','--safety-check')
Invoke-ReleaseCheck $check @('--self-test','--access-check')
Invoke-ReleaseCheck $check @('--self-test','--fast','--access-check')
Invoke-ReleaseCheck $exe '--verify-release'
$body=@{tag_name="v$Version";name="ZZSearch v$Version";body=(($Notes -join "`n")+"`n`nZZSearch.exe SHA-256: $($data.sha256)");draft=$true;prerelease=$false}
$release=Invoke-RestMethod "$api/releases" -Method Post -Headers $headers -ContentType 'application/json; charset=utf-8' -Body ($body|ConvertTo-Json) -MaximumRedirection 0
$id=[long]$release.id
Write-Host "已创建草稿 $($release.html_url)，后续失败请在 GitHub 检查草稿。"
foreach($file in @($exe,$manifest,"$manifest.sig")){
    $name=Split-Path $file -Leaf
    $upload="https://uploads.github.com/repos/$Repository/releases/$id/assets?name=$name"
    $asset=Invoke-RestMethod $upload -Method Post -Headers $headers -InFile $file -ContentType 'application/octet-stream' -MaximumRedirection 0
    $digest='sha256:'+(Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
    if($asset.state -ne 'uploaded' -or $asset.name -cne $name -or $asset.digest -ne $digest){throw "附件校验失败：$name"}
}
if($Draft){Write-Host '已验证附件，保留草稿。';return}
$result=Invoke-RestMethod "$api/releases/$id" -Method Patch -Headers $headers -ContentType 'application/json' -Body '{"draft":false,"make_latest":"true"}' -MaximumRedirection 0
Write-Host "已发布 $($result.html_url)"
