<#
.SYNOPSIS
  将 dist/ 中已打包的产物发布到 GitHub Release。
.DESCRIPTION
  需要已安装 gh CLI，并通过 GH_TOKEN/GITHUB_TOKEN 提供仓库写权限。
  若对应 tag 的 Release 已存在，则覆盖上传产物；否则新建 Release。
.PARAMETER Tag
  Git tag，例如 v0.1.0。
.PARAMETER Dist
  打包产物目录，相对仓库根目录。
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,
    [string]$Dist = "dist"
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
    $assets = @(
        $zip.FullName,
        "$($zip.FullName).sha256",
        (Join-Path $distPath "RustDeskLocal.exe"),
        (Join-Path $distPath "RustDeskLocal.exe.sha256")
    )
    foreach ($asset in $assets) {
        if (-not (Test-Path -LiteralPath $asset)) {
            throw "缺少发布资产：$asset"
        }
    }

    $notes = @"
RustDeskLocal $Tag（Windows x64，仅局域网使用，MIT License）

本版本包含：
- 实时屏幕与键鼠控制、多显示器与全部显示器合并视图
- 随机/永久/混合密码验证、点击审批、会话权限与 IP 黑白名单
- 隐私屏、剪贴板文本/富文本/图片/文件双向同步
- 文件传输（目录递归、断点续传）与独立远程文件管理器
- 文字聊天（双向）与只读模式
- 帧级加密、禁止本机连本机、系统托盘/开机自启/防火墙放行

校验文件：请下载后核对 SHA256；开源许可见发行包内 LICENSE。
"@

    # 先探测 Release 是否已存在；查询失败不应中断后续创建流程
    $ErrorActionPreference = "Continue"
    & gh release view $Tag --json tagName *> $null
    $releaseExists = ($LASTEXITCODE -eq 0)
    $ErrorActionPreference = "Stop"

    if ($releaseExists) {
        & gh release upload $Tag @assets --clobber
        if ($LASTEXITCODE -ne 0) {
            throw "上传现有 Release 资产失败"
        }
    }
    else {
        & gh release create $Tag @assets --title "RustDeskLocal $Tag" --notes $notes --verify-tag
        if ($LASTEXITCODE -ne 0) {
            throw "创建 GitHub Release 失败"
        }
    }
    Write-Output "已发布 GitHub Release：$Tag"
}
finally {
    Pop-Location
}