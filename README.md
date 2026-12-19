<div align="center">

<img src="docs/screenshots/bobo-hero.png" alt="Echo 吉祥物波波" width="160">

# Echo

**你和 Windows 的每一天，都值得被记住。**

[![Release](https://img.shields.io/github/v/release/Mystic-Stars/echo)](https://github.com/Mystic-Stars/echo/releases)
[![License: GPL v3](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%201903%2B%20%2F%2011-0078D4)](https://github.com/Mystic-Stars/echo)
[![CI](https://github.com/Mystic-Stars/echo/actions/workflows/ci.yml/badge.svg)](https://github.com/Mystic-Stars/echo/actions/workflows/ci.yml)

[下载安装](https://github.com/Mystic-Stars/echo/releases) · [官网](https://mystic-stars.github.io/echo) · [问题反馈](https://github.com/Mystic-Stars/echo/issues)

</div>

## 安装

1. 前往 [Releases](https://github.com/Mystic-Stars/echo/releases) 下载最新的 `Echo-Setup-<版本>.exe`（可用 `SHA256SUMS.txt` 校验）
2. 双击运行，按向导完成安装——按用户安装，不需要管理员权限
3. 安装完成后 Echo 自动在后台运行（托盘图标），从开始菜单打开界面

要求 Windows 10 1903+ / Windows 11。升级直接覆盖安装，数据保留；卸载时可选择是否删除记录。

## 界面截图

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/home-dark.png">
  <img src="docs/screenshots/home-light.png" alt="主页">
</picture>

<table>
  <tr>
    <td width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/screen-dark.png">
        <img src="docs/screenshots/screen-light.png" alt="屏幕使用">
      </picture>
    </td>
    <td width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/keyboard-dark.png">
        <img src="docs/screenshots/keyboard-light.png" alt="键盘统计">
      </picture>
    </td>
  </tr>
  <tr>
    <td>
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/notifications-dark.png">
        <img src="docs/screenshots/notifications-light.png" alt="通知管理">
      </picture>
    </td>
    <td>
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/report-dark.png">
        <img src="docs/screenshots/report-light.png" alt="周报">
      </picture>
    </td>
  </tr>
</table>

## 功能

- **屏幕时间**：日 / 周 / 月趋势、应用排行、日历热力图，看视频和全屏游戏自动继续计时
- **键鼠统计**：按键热力图、快捷键排行、点击与滚轮次数、鼠标里程
- **报告**：周报、月报、年度回响，可导出 PNG 分享
- **成就与仪式**：早安 / 收工卡片、里程碑、节日彩蛋，吉祥物波波全程陪伴
- **提醒**：久坐、护眼 20-20-20、深夜、应用额度，全屏与游戏时自动免打扰
- 在「设置 → 记录 → 统计与提醒时区」选择跟随系统或固定 UTC 偏移。例如选择 UTC+08:00 北京后，即使 Windows 改了时区，Echo 仍按北京时间划分每天的统计和安排提醒。
- **外观**：亮色 / 暗色主题，强调色可换

## 隐私

- 只计数，不记录内容：不保存输入文本和按键顺序
- 数据只存本机：无账号、无遥测，离线可用
- 唯一的联网是检查更新（只请求 GitHub Releases，可在设置中关闭）
- 在「设置 → 记录」中切换排除名单和白名单。开启白名单后，只统计名单内应用的使用时间和键鼠输入。可以搜索使用过的应用，也可以直接输入文件名，例如 Code.exe。
- 随时可暂停记录、导出数据、一键删除全部记录

## 常见问题

**Echo 会影响电脑性能吗？**
不会。后台进程为原生 Rust 编写，常驻内存目标不到 8 MB，平均 CPU 占用低于 0.1%；界面只在打开时运行，关闭即退出。

**为什么必须安装使用？**
开机自启、系统通知和卡片弹窗依赖安装时注册的系统入口，所以不提供免安装版。安装不需要管理员权限。

**数据存在哪里？可以带走吗？**
全部在 `%LOCALAPPDATA%\Echo\` 下，可在设置中导出 CSV / JSON。换机备份与恢复已在[路线图](docs/ROADMAP.md)中。

## 参与开发

Echo 使用 Rust + [Slint](https://slint.dev) 构建。构建命令、目录结构和提交规范见 [CLAUDE.md](CLAUDE.md)，
技术方案见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)，当前进度与发布计划见 [docs/ROADMAP.md](docs/ROADMAP.md)。
欢迎到 [Issues](https://github.com/Mystic-Stars/echo/issues) 反馈问题和建议。

## 致谢与许可

Echo 以 [GPL-3.0](LICENSE) 许可证开源。

- 开发与插画在 **Astra 6.3** 与 **Opus 5.5** 协助下完成
- 在 [LINUX DO](https://linux.do) 开源推广，欢迎各位佬友来交流、提 Issue 和 PR
- [Slint](https://slint.dev) — 界面框架（GPL-3.0）
- [Lucide](https://lucide.dev) — 界面图标（ISC）
- [SQLite](https://sqlite.org) — 本地数据库（公有领域）
- [HarmonyOS Sans](https://developer.huawei.com/consumer/cn/design/resource/) — 界面字体

完整第三方声明见 [installer/THIRD-PARTY-NOTICES.txt](installer/THIRD-PARTY-NOTICES.txt)。

---

<div align="center">

波波 (Bobo) 是 Echo 的吉祥物——一团有了生命的回声。

**你和 Windows 的每一天，都值得被记住。**

</div>
