<#
.SYNOPSIS
  将 dist/ 中已打包并签名的产物发布到 GitHub Release。
.DESCRIPTION
  需要已安装 gh CLI，并通过 GH_TOKEN/GITHUB_TOKEN 提供仓库写权限（GitHub Actions 内置 token 即可）。
  默认先上传制品与校验文件，再上传签名与更新元数据；更新元数据最后发布，
  已发布签名更新元数据的 Release 不允许覆盖，修正产物必须使用新的 tag。
.PARAMETER Tag
  Git tag，例如 v0.1.0。
.PARAMETER Dist
  打包产物目录，相对仓库根目录。
.PARAMETER SkipUpdateMetadata
  未配置更新签名种子时使用：只发布离线完整包与裸 exe 及校验文件，不上传更新元数据，
  客户端自动更新不会发现该版本，需手动下载安装。
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,
    [string]$Dist = "dist",
    [switch]$SkipUpdateMetadata
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($Tag -notmatch '^v[0-9A-Za-z._-]+$') {
    throw "非法 tag：$Tag"
}
if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
    throw "未找到 gh CLI，无法发布 GitHub Release"
}

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $distPath = if ([System.IO.Path]::IsPathRooted($Dist)) { $Dist } else { Join-Path $root $Dist }
    $zip = Get-ChildItem -LiteralPath $distPath -Filter "RustDeskLocal-$Tag-windows-x64.zip" -File -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($null -eq $zip) {
        throw "未找到发行包 $distPath/RustDeskLocal-$Tag-windows-x64.zip，请先运行 scripts/package.ps1"
    }
    $metadataName = "rustdesklocal-update.json"
    $signatureName = "rustdesklocal-update.json.sig"
    $rawExe = Join-Path $distPath "RustDeskLocal.exe"
    $metadata = Join-Path $distPath $metadataName
    $signature = Join-Path $distPath $signatureName
    $artifacts = @(
        $zip.FullName,
        "$($zip.FullName).sha256",
        $rawExe,
        "$rawExe.sha256"
    )
    $requiredAssets = if ($SkipUpdateMetadata) { $artifacts } else { $artifacts + @($signature, $metadata) }
    foreach ($asset in $requiredAssets) {
        if (-not (Test-Path -LiteralPath $asset)) {
            $hint = if ($SkipUpdateMetadata) { "请先运行 scripts/package.ps1" } else { "tag 发布前需运行 scripts/sign-update.ps1" }
            throw "缺少发布资产：$asset（$hint）"
        }
    }

    $updateNote = if ($SkipUpdateMetadata) {
        "- 本次未配置更新签名种子，未发布更新元数据；客户端不会自动发现此版本，请手动下载安装"
    } else {
        "- Ed25519 签名的更新元数据与 SHA256 校验，支持应用内自动更新"
    }
    $notes = @"
RustDeskLocal $Tag（Windows x64，仅局域网使用，MIT License）

本版本包含：
- 实时屏幕与键鼠控制、多显示器与全部显示器合并视图
- 随机/永久/混合密码验证、点击审批、会话权限与 IP 黑白名单
- 隐私屏、剪贴板文本/富文本/图片/文件双向同步
- 文件传输（目录递归、断点续传）与独立远程文件管理器
- 文字聊天（双向）、只读模式与会话键盘快捷键
- 帧级加密、禁止本机连本机、系统托盘/开机自启/防火墙放行
$updateNote
- 离线完整包内含 install.ps1 / uninstall.ps1，可直接当前用户安装或卸载
- 设置页与命令行均支持导出脱敏诊断包

校验文件：请下载后核对 SHA256；开源许可见发行包内 LICENSE。
"@

    # 先探测 Release 是否已存在；查询失败不应中断后续创建流程
    $ErrorActionPreference = "Continue"
    $existingJson = & gh release view $Tag --json assets 2>$null
    $releaseExists = ($LASTEXITCODE -eq 0)
    $ErrorActionPreference = "Stop"

    if ($releaseExists) {
        $existingAssets = @()
        if (-not [string]::IsNullOrWhiteSpace(($existingJson -join ""))) {
            $existingAssets = @((($existingJson -join "") | ConvertFrom-Json).assets | ForEach-Object { $_.name })
        }
        if ($existingAssets -contains $metadataName) {
            if ($SkipUpdateMetadata) {
                throw "Release $Tag 已发布签名更新元数据，不能用 -SkipUpdateMetadata 覆盖；请使用新的 tag"
            }
            throw "Release $Tag 已发布签名更新元数据，不允许覆盖；请使用新的 tag 重新发布"
        }
    }
    else {
        & gh release create $Tag --title "RustDeskLocal $Tag" --notes $notes --verify-tag
        if ($LASTEXITCODE -ne 0) {
            throw "创建 GitHub Release 失败"
        }
    }

    # 制品先上传；启用更新元数据时，随后上传签名，最后上传元数据供客户端发现更新
    & gh release upload $Tag @artifacts --clobber
    if ($LASTEXITCODE -ne 0) {
        throw "上传 Release 制品失败"
    }
    if (-not $SkipUpdateMetadata) {
        & gh release upload $Tag $signature --clobber
        if ($LASTEXITCODE -ne 0) {
            throw "上传更新签名失败"
        }
        & gh release upload $Tag $metadata
        if ($LASTEXITCODE -ne 0) {
            throw "上传签名更新元数据失败"
        }
    }
    if ($SkipUpdateMetadata) {
        Write-Output "已发布 GitHub Release（未包含更新元数据）：$Tag"
    } else {
        Write-Output "已发布 GitHub Release：$Tag"
    }
}
finally {
    Pop-Location
}