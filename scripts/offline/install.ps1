<#
.SYNOPSIS
  离线安装 RustDeskLocal 到当前用户目录（无需联网）。
.DESCRIPTION
  在解压后的离线完整包目录中运行；复制程序、文档与卸载脚本，
  创建桌面和开始菜单快捷方式。可选安装 Windows 后台服务（需管理员权限）。
.PARAMETER InstallDir
  安装目录，默认 %LOCALAPPDATA%\Programs\RustDeskLocal。
.PARAMETER InstallService
  同时安装并启动后台服务（需要管理员 PowerShell）。
.PARAMETER NoDesktopShortcut
  不创建桌面快捷方式。
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Programs\RustDeskLocal"),
    [switch]$InstallService,
    [switch]$NoDesktopShortcut
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$source = Split-Path -Parent $MyInvocation.MyCommand.Path
$exeName = "RustDeskLocal.exe"
$sourceExe = Join-Path $source $exeName
if (-not (Test-Path -LiteralPath $sourceExe)) {
    throw "未找到 $exeName，请在解压后的离线完整包目录中运行本脚本"
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
foreach ($name in @($exeName, "README.md", "LICENSE", "install.ps1", "uninstall.ps1")) {
    $from = Join-Path $source $name
    if (Test-Path -LiteralPath $from) {
        Copy-Item -LiteralPath $from -Destination (Join-Path $InstallDir $name) -Force
    }
}
$driverSource = Join-Path $source "usbmmidd_v2"
if (Test-Path -LiteralPath $driverSource) {
    $driverTarget = Join-Path $InstallDir "usbmmidd_v2"
    if (Test-Path -LiteralPath $driverTarget) {
        Remove-Item -LiteralPath $driverTarget -Recurse -Force
    }
    Copy-Item -LiteralPath $driverSource -Destination $driverTarget -Recurse -Force
}
Set-Content -LiteralPath (Join-Path $InstallDir ".rustdesklocal-offline-install") -Value "offline" -Encoding ascii

$targetExe = Join-Path $InstallDir $exeName
$shell = New-Object -ComObject WScript.Shell

function New-RustDeskLocalShortcut([string]$LinkPath) {
    if ([string]::IsNullOrWhiteSpace($LinkPath)) {
        return
    }
    $parent = Split-Path -Parent $LinkPath
    if ($parent) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $shortcut = $shell.CreateShortcut($LinkPath)
    $shortcut.TargetPath = $targetExe
    $shortcut.WorkingDirectory = $InstallDir
    $shortcut.Description = "RustDeskLocal 局域网远程桌面"
    $shortcut.Save()
}

if (-not $NoDesktopShortcut) {
    $desktop = [Environment]::GetFolderPath("Desktop")
    if (-not [string]::IsNullOrWhiteSpace($desktop)) {
        New-RustDeskLocalShortcut (Join-Path $desktop "RustDeskLocal.lnk")
    }
}
$programs = [Environment]::GetFolderPath("Programs")
if (-not [string]::IsNullOrWhiteSpace($programs)) {
    New-RustDeskLocalShortcut (Join-Path $programs "RustDeskLocal.lnk")
}

if ($InstallService) {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "安装后台服务需要管理员权限，请以管理员身份运行 PowerShell 后重试"
    }
    & $targetExe --install-service
    if ($LASTEXITCODE -ne 0) {
        throw "后台服务安装失败（退出码 $LASTEXITCODE）"
    }
}

Write-Output "已离线安装到：$InstallDir"
Write-Output "可通过桌面或开始菜单快捷方式启动 RustDeskLocal。"