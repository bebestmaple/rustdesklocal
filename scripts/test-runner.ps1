# Cargo 测试运行器：把带哈希的测试包复制为 target/test-bin/<稳定名称>.exe 后执行。
# 通过 .cargo/config.toml 的 target.cfg(windows).runner 自动调用，无需手工指定。
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$TestArgs
)

$ErrorActionPreference = 'Stop'
if (-not $TestArgs -or $TestArgs.Length -eq 0) {
    Write-Error '缺少可执行文件路径参数'
    exit 1
}

$exe = $TestArgs[0]
$rest = @()
if ($TestArgs.Length -gt 1) {
    $rest = $TestArgs[1..($TestArgs.Length - 1)]
}

$base = [System.IO.Path]::GetFileNameWithoutExtension($exe)
# 只有 Cargo 生成的测试包才带 16 位十六进制哈希后缀；cargo run 的常规可执行文件直接运行
if ($base -notmatch '-[0-9a-fA-F]{16}$') {
    & $exe @rest
    exit $LASTEXITCODE
}

$repoRoot = Split-Path -Parent $PSScriptRoot
$destDir = Join-Path $repoRoot 'target\test-bin'
New-Item -ItemType Directory -Force -Path $destDir | Out-Null

# 去掉 Cargo 附加的哈希后缀，得到稳定文件名
$stableBase = $base -replace '-[0-9a-fA-F]{16}$', ''
$dest = Join-Path $destDir ($stableBase + '.exe')

# 限制并行测试数：项目集成测试会并发拉起大量被控端推流线程与软件编解码器，
# 默认按全部逻辑核并发时容易在握手/回显处超时；外部已显式配置时不覆盖。
if (-not $env:RUST_TEST_THREADS) {
    $env:RUST_TEST_THREADS = [string][Math]::Max(1, [Math]::Min(4, [Environment]::ProcessorCount))
}

Copy-Item -LiteralPath $exe -Destination $dest -Force
& $dest @rest
exit $LASTEXITCODE