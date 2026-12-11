# UNRELEASED

> 每次完成一个功能项、交互调整或问题修复后，立即在下方对应分组追加一条说明；版本发布时将全部内容归档到 `docs/releases/V<版本号>.md` 并重置本文件。

## 新增与改进

- （待补充）

## 问题修复

- 修复 Clash Verge Rev 的 `config.yaml` 含 `tun.route-exclude-address`（含空列表 `[]`）时，在重载或开关 TUN 阶段覆盖并清空 `Script.js` 中 Flow TUN 排除地址的问题：无用户自定义项时自动清理该空键以恢复 `Script.js` 生效，有自定义项时保留原项并同步写入；检测到 Clash Verge 内存缓存覆盖 `Script.js` 时给出重启提示。

## 升级与使用说明

- （待补充）
