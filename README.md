# PixivBot

[![CI](https://github.com/icceey/pixivbot/actions/workflows/ci.yml/badge.svg)](https://github.com/icceey/pixivbot/actions/workflows/ci.yml)
[![Docker Build](https://github.com/icceey/pixivbot/actions/workflows/docker.yml/badge.svg)](https://github.com/icceey/pixivbot/actions/workflows/docker.yml)
[![Release](https://github.com/icceey/pixivbot/actions/workflows/release.yml/badge.svg)](https://github.com/icceey/pixivbot/actions/workflows/release.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust Version](https://img.shields.io/badge/rust-1.94%2B-blue.svg)](https://www.rust-lang.org/)
[![Docker Image](https://img.shields.io/badge/docker-ghcr.io-blue)](https://github.com/icceey/pixivbot/pkgs/container/pixivbot)

简体中文 | [English](docs/README.en.md) | [繁體中文](docs/README.zh-TW.md) | [文言文](docs/README.lzh.md) | [Esperanto](docs/README.eo.md) | [Ελληνικά](docs/README.el.md) | [संस्कृतम्](docs/README.sa.md) | [火星语](docs/README.mars.md) | [Kiswahili](docs/README.sw.md)

基于 Rust 的多渠道二次元图源 Telegram 机器人，统一支持 **Pixiv**、**Booru** 与 **E-Hentai / ExHentai** 订阅推送与按需导出。

> 📚 **完整文档**：
> - **[v1.0 使用手册](docs/user-guide.md)** — 命令语法、过滤参数、投递组合、群组/频道作用域与按需导出说明
> - **[v1.0 配置手册](docs/configuration.md)** — 全部 `config.toml` 配置项、默认值、环境变量映射与 `v0.x → v1.0` 迁移对照
> - **[架构文档](docs/architecture.md)** — 模块边界、调度状态机与媒体发布流水线

## 功能特性

- **三大平等可选渠道**：
  - **Pixiv**：画师订阅、官方排行榜、标签近似热榜、直接发送作品/画师链接识别，以及合集/画师作品/公开收藏/日期榜/pixivision 专题导出。
  - **Booru**：支持任意数量的 Moebooru / Danbooru / Gelbooru 站点标签流、热门榜、定时随机推送与图池导出，可选 FlareSolverr 绕过。
  - **E-Hentai / ExHentai**：原生搜索语法订阅与按需画廊获取，支持共享下载队列、GP/流量配额门控、后台慢速下载通道与结果复用。
  - 每个渠道均可独立启停，未启用的渠道会自动隐藏对应命令且不启动后台引擎。
- **统一单图 / 多图投递组合**：
  - 单张静态图支持 `photo` / `file` 任意非空组合；多张静态图支持 `album` / `file` / `zip` / `tg`（`telegraph`）任意非空组合，可设置渠道全局默认并按单订阅或单次命令覆盖。
  - 共享 `[telegraph]` 与 `[image_upload]`（`pixi` / `catbox` / `s3` / `ipfs3`，支持 ipfS3 预览网关延迟回写），全渠道复用。
  - Pixiv 动图（Ugoira）自动转 MP4 发送，Booru 视频直接发送。
- **收敛的命令体系与 HTML 交互渲染**：
  - 按 `#<id>` 统一管理跨渠道订阅（`/list`、`/edit`、`/unsub`），全订阅命令支持 `ch=` 远程管理频道。
  - 交互消息采用 `ParseMode::Html` 渲染，`/help` 根据当前启用渠道动态生成带可折叠明细（`<blockquote expandable>`）的帮助页。
  - 聊天级敏感内容模糊（含 `#AI生成` 识别）、敏感/排除标签与群组免 `@` 响应通过 `/settings` 内联面板管理。
- **权限与安全**：
  - 支持 `private` / `public` 模式、Owner / 全局 Bot Admin 与 Telegram 群管理员实时鉴权；`/setadmin` / `/unsetadmin` 变更后即时刷新目标用户命令菜单。

## 快速开始

### 使用 Docker Compose（推荐）

稳定版镜像发布精确版本、语义化滚动标签与最新标签：`v1.0.0`、`v1.0`、`v1`、`latest`（测试通道为 `vX.Y.Z-beta` / `latest-beta`、`vX.Y.Z-alpha` / `latest-alpha`）。

1. 克隆仓库并准备配置：

   ```bash
   git clone https://github.com/icceey/pixivbot.git
   cd pixivbot
   cp config.toml.example config.toml
   # 编辑 config.toml，填入 Telegram Bot Token 以及你希望启用的渠道配置
   ```

2. 启动容器：

   ```bash
   docker compose up -d
   ```

### 从源码构建

前置要求：Rust 1.94（由 `rust-toolchain.toml` 指定）、SQLite；启用 Pixiv Ugoira MP4 转码时需安装 FFmpeg 开发库与 `pkg-config`。

```bash
git clone https://github.com/icceey/pixivbot.git
cd pixivbot
cp config.toml.example config.toml
cargo run --release --features ffmpeg-codec
```

## 令牌与配置

- **必需**：通过 [@BotFather](https://t.me/BotFather) 获取 Telegram Bot Token 填入 `telegram.bot_token`，并强烈建议显式配置 `telegram.owner_id`（避免公网部署时首位交互用户自动成为 Owner）。
- **按需启用渠道**：
  - Pixiv：使用 [get-pixivpy-token](https://github.com/eggplants/get-pixivpy-token) 获取 Refresh Token 填入 `[pixiv].refresh_token`（留空或设置 `enabled = false` 即可无 Pixiv 运行）。
  - Booru / E-Hentai / Telegraph / 图床：参见 [config.toml.example](config.toml.example) 与 **[配置手册](docs/configuration.md)**。
- 所有配置项均支持 `PIX__<SECTION>__<KEY>` 环境变量覆盖，请勿将本地 `config.toml` 提交到版本控制。

## 命令一览

命令菜单按已启用渠道与用户权限动态注册，完整参数语法与示例见 **[使用手册](docs/user-guide.md)**：

| 分类 | 命令 | 说明 |
| --- | --- | --- |
| **Pixiv 订阅** | `/sub`、`/subrank`、`/subtag` | 订阅画师、官方排行榜、标签近似热榜（支持 `+tag`/`-tag`、阈值与 `single`/`multi`/`size`） |
| **Booru 订阅** | `/bsub`、`/brank`、`/brand` | 订阅 Booru 标签流/排序流、站点热门榜（`day`/`week`/`month`）、定时随机推送 |
| **E-Hentai 订阅** | `/esub` | 原生搜索语法订阅画廊（支持评分、页数、分类与多路投递组合） |
| **统一管理** | `/list`、`/edit`、`/unsub` | 按渠道查看订阅（`#<id>`）、增量编辑参数或恢复默认、统一退订（支持回复推送退订） |
| **按需导出与队列** | `/download`、`/telegraph`、`/queue` | 统一导出 Pixiv/Booru 作品、集合、图池与 EH 画廊（`out=photo\|file\|album\|zip\|tg`），查看异步队列 |
| **设置与状态** | `/settings`、`/info`、`/help`、`/cancel` | 管理聊天模糊/标签/群组响应设置、查看系统与 EH 流量/GP 状态、动态帮助 |
| **管理命令** | `/enablechat`、`/disablechat`、`/setadmin`、`/unsetadmin` | 启停聊天（全局或群管理员）、管理全局 Bot Admin（仅 Owner，自动同步命令菜单） |

## 从 v0.x 升级到 v1.0（零停机）

- **只读挂载直接兼容**：启动时 `legacy_v0` 内存适配层会自动将旧版 `config.toml` 键名与旧 `PIX__*` 环境变量映射到 v1.0 结构并记录 `WARN` 日志（若新旧键同时存在且值冲突则明确报错退出），Docker 只读挂载 `./config.toml:/app/config.toml:ro` 可直接拉新镜像重启。
- **永久升级宿主机配置文件**：
  ```bash
  pixivbot migrate-config ./config.toml --in-place          # 自动生成 config.toml.bak 并原地更新
  pixivbot migrate-config ./config.toml -o config.v1.toml   # 输出到新文件
  ```
- **数据库热备份与原地迁移**：首次升级执行 v1 迁移前，机器人自动通过 SQLite 原生 `VACUUM INTO` 生成事务一致的 `<db>.pre-v1.bak` 备份（兼容 WAL 模式），随后原地迁移订阅表、游标与历史记录，不丢订阅也不重复推送。详细旧键映射对照见 **[配置手册](docs/configuration.md)**。

## 贡献与许可证

- 开发与贡献指南请参阅 [CONTRIBUTING.md](CONTRIBUTING.md) 与 [架构文档](docs/architecture.md)。
- 本项目基于 [MIT](LICENSE) 许可证开源。

## 致谢

- **[PixivPy](https://github.com/upbit/pixivpy)**：Pixiv API 实现的重要参考。
- **AI 助手**：感谢 GitHub Copilot、Claude 和 Gemini 在开发过程中提供的技术支持。
