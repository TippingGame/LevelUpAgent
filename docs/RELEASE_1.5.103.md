# LevelUpAgent 1.5.103

## 创作空间视频生成

- 支持 `即梦-Seedance-2.6` 和 `即梦-Seedance-2.6-Flash`，分别映射到 XiaoK 模型 `jimeng-sd-2.6` 和 `jimeng-sd-2.6-flash`。
- 即梦 Seedance 的版本模型按 `主版本.次版本` 命名规则识别，未知版本可显示并提交文本生成请求。参考素材能力只有在型号规格已知时才开放。
- 服务端、在线 Agent 和桌面 Agent 保留用户选择的公开模型名，用于模型映射、路由和计费。

使用这些型号需要 LevelUpAPI 支持对应视频映射。未知版本的时长和清晰度由上游账号校验。

## 下载与签名

Windows x64 提供 EXE、MSI 和应用内更新签名。macOS 的 Apple Silicon 与 Intel 版本分别提供 DMG，采用 ad-hoc 签名，尚未公证。Linux x64 提供 AppImage、DEB 和 RPM。
