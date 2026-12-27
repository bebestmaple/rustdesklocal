<#
.SYNOPSIS
  卸载离线安装的 RustDeskLocal。
.DESCRIPTION
  停止程序、尝试卸载后台服务并移除快捷方式；仅删除带离线安装标记的安装目录。
  默认保留用户数据（%APPDATA%\restdesk-local），使用 -PurgeData 可一并清除。
.PARAMETER PurgeData
  同时删除当前用户的配置、密钥与日志目录。
#>
[CmdletBinding()]
param(
    [switch]$PurgeData
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Continue"

$installDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$marker = Join-Path $installDir ".rustdesklocal-offline-install"
$exe = Join-Path $installDir "RustDeskLocal.exe"

if (Test-Path -LiteralPath $exe) {
    & $exe --uninstall-service *> $null
}

Get-Process -Name "RustDeskLocal" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

$desktopLink = Join-Path ([Environment]::GetFolderPath("Desktop")) "RustDeskLocal.lnk"
if (Test-Path -LiteralPath $desktopLink) {
    Remove-Item -LiteralPath $desktopLink -Force -ErrorAction SilentlyContinue
}
$programsLink = Join-Path ([Environment]::GetFolderPath("Programs")) "RustDeskLocal.lnk"
if (Test-Path -LiteralPath $programsLink) {
    Remove-Item -LiteralPath $programsLink -Force -ErrorAction SilentlyContinue
}

if ($PurgeData) {
    $userData = Join-Path $env:APPDATA "restdesk-local"
    if (Test-Path -LiteralPath $userData) {
        Remove-Item -LiteralPath $userData -Recurse -Force -ErrorAction SilentlyContinue
    }
}

if (Test-Path -LiteralPath $marker) {
    # 避免当前目录位于安装目录内导致无法删除
    Set-Location -LiteralPath $env:TEMP
    Remove-Item -LiteralPath $installDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-Output "已卸载 RustDeskLocal。"
}
else {
    Write-Output "已移除快捷方式与后台服务；当前目录不是离线安装目录，未删除程序文件。"
}
if ($PurgeData) {
    Write-Output "已清除当前用户数据目录。"
}
else {
    Write-Output "已保留用户配置与日志（如需清除请加 -PurgeData）。"
}