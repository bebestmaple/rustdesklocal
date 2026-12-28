<#
.SYNOPSIS
  打包 Windows x64 发行产物：完整 zip、裸 exe 及对应 SHA256 文件。
.DESCRIPTION
  产物输出到仓库根目录的 dist/ 目录（可通过 -Dist 指定），包含 README.md 与 LICENSE。
.PARAMETER Version
  版本标识，默认依次取 GitHub tag、GitHub SHA 或 git describe。
.PARAMETER Dist
  输出目录，相对仓库根目录。
.PARAMETER VirtualDisplayDir
  可选的虚拟显示驱动目录（usbmmidd_v2）；提供时一并打入发布包用于隐私屏降级。
#>
[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$Dist = "dist",
    [string]$VirtualDisplayDir = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    if ([string]::IsNullOrWhiteSpace($Version)) {
        if ($env:GITHUB_REF_TYPE -eq "tag" -and -not [string]::IsNullOrWhiteSpace($env:GITHUB_REF_NAME)) {
            $Version = $env:GITHUB_REF_NAME
        }
        elseif (-not [string]::IsNullOrWhiteSpace($env:GITHUB_SHA)) {
            $Version = "dev-{0}" -f $env:GITHUB_SHA.Substring(0, 7)
        }
        else {
            $described = (& git describe --tags --always 2>$null | Select-Object -First 1)
            if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace($described)) {
                $Version = "$described".Trim()
            }
            else {
                $Version = "dev"
            }
        }
    }
    if ($Version -notmatch '^[0-9A-Za-z._-]+$') {
        throw "非法版本标识：$Version"
    }

    $exe = Join-Path $root "target/release/RustDeskLocal.exe"
    if (-not (Test-Path -LiteralPath $exe)) {
        throw "未找到构建产物 $exe，请先执行 cargo build --release -p restdesk-app --locked"
    }

    $distPath = if ([System.IO.Path]::IsPathRooted($Dist)) { $Dist } else { Join-Path $root $Dist }
    New-Item -ItemType Directory -Force -Path $distPath | Out-Null
    # 只清理本脚本生成的旧产物，避免误删输出目录中的其他文件
    Get-ChildItem -LiteralPath $distPath -File |
        Where-Object { $_.Name -like "RustDeskLocal*" } |
        Remove-Item -Force

    $baseName = "RustDeskLocal-$Version-windows-x64"
    $stage = Join-Path $distPath $baseName
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    Copy-Item -LiteralPath $exe -Destination (Join-Path $stage "RustDeskLocal.exe")
    Copy-Item -LiteralPath (Join-Path $root "README.md") -Destination (Join-Path $stage "README.md")
    Copy-Item -LiteralPath (Join-Path $root "LICENSE") -Destination (Join-Path $stage "LICENSE")
    # 离线完整包附带当前用户安装/卸载脚本，解压后无需联网即可安装
    Copy-Item -LiteralPath (Join-Path $root "scripts/offline/install.ps1") -Destination (Join-Path $stage "install.ps1")
    Copy-Item -LiteralPath (Join-Path $root "scripts/offline/uninstall.ps1") -Destination (Join-Path $stage "uninstall.ps1")

    $driverDir = $VirtualDisplayDir
    if ([string]::IsNullOrWhiteSpace($driverDir)) {
        $candidate = Join-Path $root "research/third_party/usbmmidd_v2"
        if (Test-Path -LiteralPath $candidate) {
            $driverDir = $candidate
        }
    }
    elseif (-not [System.IO.Path]::IsPathRooted($driverDir)) {
        $driverDir = Join-Path $root $driverDir
    }
    if (-not [string]::IsNullOrWhiteSpace($driverDir)) {
        $required = @("deviceinstaller64.exe", "usbmmIdd.inf", "License.txt")
        foreach ($name in $required) {
            if (-not (Test-Path -LiteralPath (Join-Path $driverDir $name))) {
                throw "虚拟显示驱动目录缺少 $name：$driverDir"
            }
        }
        Copy-Item -LiteralPath $driverDir -Destination (Join-Path $stage "usbmmidd_v2") -Recurse -Force
        Write-Output "已附带虚拟显示驱动：$driverDir"
    }
    else {
        Write-Output "未提供虚拟显示驱动目录，发布包不包含虚拟显示隐私屏降级驱动"
    }

    $zip = Join-Path $distPath "$baseName.zip"
    Compress-Archive -Path (Join-Path $stage "*") -DestinationPath $zip -Force
    $hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath "$zip.sha256" -Value "$hash  $baseName.zip" -Encoding ascii
    Remove-Item -LiteralPath $stage -Recurse -Force

    # 自动更新资产：裸 exe 与对应 SHA256
    $raw = Join-Path $distPath "RustDeskLocal.exe"
    Copy-Item -LiteralPath $exe -Destination $raw
    $exeHash = (Get-FileHash -LiteralPath $raw -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -LiteralPath "$raw.sha256" -Value "$exeHash  RustDeskLocal.exe" -Encoding ascii

    Write-Output "打包完成：$zip"
    Write-Output "校验文件：$zip.sha256、$raw.sha256"
}
finally {
    Pop-Location
}