# LevelUpAgent 1.5.102

## 创作空间视频生成

- 修复选择「即梦-2.5-Video」或「即梦-2.5-Flash-Video」时走通用表单的问题。现在使用 Seedance 渠道的 JSON 请求，带上时长、清晰度和画幅。
- 即梦 2.0、2.5、2.6 及支持的 Flash 中文别名会显示对应的参考图、视频和音频入口。HappyWan-Video 支持混合参考，Magi-2.0-Video 保持纯文本生成。
- 发送请求时保留用户选定的模型名，方便网关按账号配置路由和计费。

使用这些别名需要网关支持相应的视频模型。自建 LevelUpAPI 请同步更新服务端，并核对小K账号的模型映射与分组视频价格。

## 下载与签名

Windows x64 提供 EXE、MSI 和应用内更新签名。macOS 的 Apple Silicon 与 Intel 版本分别提供 DMG，采用 ad-hoc 签名，尚未公证。Linux x64 提供 AppImage、DEB 和 RPM。
