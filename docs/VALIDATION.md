# 验证说明

## Windows x64

在项目根目录运行下列命令。需要 Rust 稳定版、MSVC 构建工具、Python 3 和 NSIS 3。已缓存依赖时可为 `build.ps1` 加上 `-Offline`。

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --lib --bins --tests --locked -- -D warnings
.\build.ps1 test
.\build.ps1 release
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
$bin = Join-Path $target 'release'
python tests/channel_process.py --exe "$bin/securecrt-session.exe" --data "$target/channel-smoke"
python tests/service_process.py --exe "$bin/securecrt-bridge.exe"
$report = (& "$bin/securecrt-bridge.exe" --installer-self-test | Out-String) | ConvertFrom-Json
if (!$report.ok -or $report.mutations -ne 0) { throw 'Installer self-test failed' }
.\package.ps1
```

| 检查 | 预期结果 |
| --- | --- |
| 配置与安装 | 拒绝损坏的配置，保留用户修改。批量预检遇到占用时不会替换其余文件。 |
| 脚本与回调 | 模拟宿主可获取全局分发接口。取消会阻止尚未发送的操作，清理回调不会掩盖已发生的错误。 |
| 故障恢复 | 模拟超时、回执丢失和服务重启，检查重试上限和未知结果保护。 |
| 本机服务 | 使用临时目录和回环地址，验证并发启动、停止与状态保存。 |
| 诊断 | 用合成数据验证日志不含原始异常，摘要不接受未声明字段或错误类型。 |
| 安装界面 | 隐藏窗口自检覆盖控件和错误恢复，全程不执行安装。 |

这些检查使用模拟宿主和临时数据，不需要登录 SSH。真实 SecureCRT 版本兼容性、安装向导点击、升级与卸载仍需在独立测试环境中单独验证。

## 发布前检查

仅打包已跟踪的源码、构建脚本、文档和许可证。核对版本号、安装器内嵌程序和校验文件。检查源码包、安装包及解压后的二进制，排除个人标识、构建路径、凭据和本机诊断记录。

报告问题时可附上公开版本号、复现步骤和检查过的 `summary.json`。请勿上传终端截图、安装备份、完整日志或本机连接文件。
