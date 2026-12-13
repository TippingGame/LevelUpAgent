# LevelUpAgent 1.5.99

## 大型工作区消息发送修复

- 修复打开大型 Unreal Engine 项目或含大型归档文件的工作区时，消息长时间停在发送阶段的问题。
- 生成会话文件变更对比时，超过 512 KiB 的文件按大小和修改时间判断变更。每次快照最多读取 8 MiB 文件内容，等待上限为 1.2 秒。达到读取上限或超时后，应用会跳过本轮文件变更对比，继续发送消息。

## 下载与签名

Windows x64 提供 EXE、MSI 和应用内更新签名。macOS 的 Apple Silicon 与 Intel 版本分别提供 DMG，采用 ad-hoc 签名，尚未公证。Linux x64 提供 AppImage、DEB 和 RPM。
