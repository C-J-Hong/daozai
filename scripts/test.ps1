# 跑测试的固定入口：把测试产生的临时数据集中到 E:\Test\Daozai，不再散落在系统盘的用户临时目录。
# 测试代码一律用 std::env::temp_dir() 建临时目录，它读 TEMP/TMP 环境变量，所以在这里改。
# 用法: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\test.ps1 [cargo test 的其余参数]
#   例: scripts\test.ps1 --lib -- data_location
# 说明: E:\Test\Daozai 由本脚本按需创建；里面的 daozai-test-* 等目录都是可丢弃的测试残留，
#       想清理时整个 E:\Test\Daozai 内容随时可以删（不含正式数据）。
$ErrorActionPreference = 'Stop'
$testRoot = 'E:\Test\Daozai'
New-Item -ItemType Directory -Force -Path $testRoot | Out-Null
$env:TEMP = $testRoot
$env:TMP = $testRoot
$env:DAOZAI_DATA_DIR = Join-Path $testRoot 'app-data'
& cargo test @args
exit $LASTEXITCODE
