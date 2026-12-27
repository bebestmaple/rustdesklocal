<#
.SYNOPSIS
  为已打包的 Release 产物生成并验证 Ed25519 签名更新元数据。
.DESCRIPTION
  需要环境变量 RUSTDESK_UPDATE_ED25519_SEED（32 字节规范 Base64 签名种子）。
  输出 dist/rustdesklocal-update.json 与 dist/rustdesklocal-update.json.sig，
  并在写入后用内嵌公钥与本地制品重新验证，避免发布端与客户端规则不一致。
.PARAMETER Tag
  Git tag，例如 v0.1.0。
.PARAMETER Dist
  打包产物目录，相对仓库根目录。
.PARAMETER PublishedAt
  RFC 3339 发布时间，默认当前 UTC 时间。
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$Tag,
    [string]$Dist = "dist",
    [string]$PublishedAt = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($Tag -notmatch '^v[0-9A-Za-z._-]+$') {
    throw "非法 tag：$Tag"
}
if ([string]::IsNullOrWhiteSpace($env:RUSTDESK_UPDATE_ED25519_SEED)) {
    throw "缺少环境变量 RUSTDESK_UPDATE_ED25519_SEED（GitHub Actions Secret 中配置更新签名种子）"
}
if ([string]::IsNullOrWhiteSpace($PublishedAt)) {
    $PublishedAt = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
}

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    $distPath = if ([System.IO.Path]::IsPathRooted($Dist)) { $Dist } else { Join-Path $root $Dist }
    $exe = Join-Path $distPath "RustDeskLocal.exe"
    $zip = Join-Path $distPath "RustDeskLocal-$Tag-windows-x64.zip"
    foreach ($path in @($exe, $zip)) {
        if (-not (Test-Path -LiteralPath $path)) {
            throw "缺少发行产物：$path，请先运行 scripts/package.ps1 -Version $Tag"
        }
    }

    $version = $Tag -replace '^[vV]', ''
    $baseUrl = "https://github.com/bebestmaple/rustdesklocal/releases/download"
    $metadata = Join-Path $distPath "rustdesklocal-update.json"
    $signature = Join-Path $distPath "rustdesklocal-update.json.sig"

    cargo build --release --locked -p restdesk-update --bin restdesk-update-signer
    if ($LASTEXITCODE -ne 0) {
        throw "构建更新元数据签发工具失败"
    }
    $signer = Join-Path $root "target/release/restdesk-update-signer.exe"
    if (-not (Test-Path -LiteralPath $signer)) {
        $signer = Join-Path $root "target/release/restdesk-update-signer"
    }
    if (-not (Test-Path -LiteralPath $signer)) {
        throw "未找到更新元数据签发工具"
    }

    & $signer check-key
    if ($LASTEXITCODE -ne 0) {
        throw "更新签名密钥校验失败"
    }

    & $signer sign `
        --artifact windows x86_64 exe $exe `
        --artifact windows x86_64 zip $zip `
        --version $version `
        --release-id $Tag `
        --release-base-url $baseUrl `
        --published-at $PublishedAt `
        --metadata-out $metadata `
        --signature-out $signature
    if ($LASTEXITCODE -ne 0) {
        throw "生成签名更新元数据失败"
    }

    & $signer verify `
        --metadata $metadata `
        --signature $signature `
        --artifact $exe `
        --artifact $zip `
        --version $version `
        --release-id $Tag `
        --release-base-url $baseUrl
    if ($LASTEXITCODE -ne 0) {
        throw "验证签名更新元数据失败"
    }
    Write-Output "已生成并验证签名更新元数据：$metadata、$signature"
}
finally {
    Pop-Location
}