# PixivBot v1.0 使用手册

> 本文档定义了 **PixivBot v1.0** 的完整交互形态、命令参数、投递模型、配置结构与升级说明，既是设计核对基准，也是正式使用手册。

---

## 一、核心概念：来源 × 过滤 × 投递

PixivBot v1.0 将「**去哪拉内容**」「**筛掉什么内容**」「**怎么发到 Telegram**」拆分为三个正交层：

1. **数据源渠道**：
   - **Pixiv**：画师作品、官方榜单、标签热榜、单作品、合集/收藏/专题。
   - **Booru**：已配置的 Moebooru / Danbooru / Gelbooru 站点（标签流、排序榜、热门榜、定时随机、Danbooru/Moebooru 图池）。
   - **E-Hentai / ExHentai**：搜索订阅、画廊按需获取。
2. **过滤层**：
   - 客户端标签过滤 `+tag` / `-tag`（Pixiv、Booru 通用；E-Hentai 保留原生搜索语法，支持直接写 `-namespace:tag`）。
   - 渠道专属过滤条件（浏览/收藏/收藏率、分数/分级、评分/页数/分类等）。
   - 聊天级敏感词与排除词（`/settings`）。
3. **统一投递层（全渠道按“单图 / 多图”划分，支持多路组合）**：
   - **单图（1 张静态图）**，通过 `single=` 配置，可任意非空组合：
     - `photo`：Telegram 预览图（经 Telegram 压缩，支持模糊遮罩 spoiler 与下载原图按钮）。
     - `file`：无损原图文件（`sendDocument` 直出原文件）。
     - 示例：`single=photo`、`single=file`、`single=photo,file`（先发预览图，同时附无损原图）。
   - **多图（≥ 2 张静态图）**，通过 `multi=` 配置，可任意非空组合：
     - `album`：Telegram 相册（每批最多 10 张，支持 spoiler）。
     - `file`：无损原图逐张发送（`sendDocument` 逐张直出）。
     - `zip`：打包为单个 ZIP 归档发送。
     - `tg`（全称 `telegraph`）：上传图床并生成 Telegraph 在线阅读链接。
     - 示例：`multi=album`、`multi=file`、`multi=zip,tg`、`multi=album,zip`、`multi=album,tg`。
   - **非静态内容**：Pixiv 动图（Ugoira）自动转 MP4 动画发送，Booru 视频（mp4/webm）直接发送，不受静态图 `single`/`multi` 选项影响。
   - **各渠道默认投递策略**（单订阅未显式传入 `single=` / `multi=` 时继承，均可在 `config.toml` 中修改全局默认，详见 [配置手册](configuration.md)）：

     | 渠道 | 默认单图 `default_single` | 默认多图 `default_multi` |
     | --- | --- | --- |
     | **Pixiv** | `["photo"]` | `["album"]` |
     | **Booru** | `["photo"]` | —（帖子均为单图） |
     | **E-Hentai** | `["photo"]` | `["zip"]`（长画廊避免默认相册刷屏） |

   - **Telegram 协议边界提示**：
     - `file` 与 `zip` 走 `sendDocument`，**Telegram 协议不支持对文档加 spoiler 模糊遮罩**；开启敏感内容模糊时仅 `photo` 与 `album` 可遮罩。
     - 官方 Bot API 单文件上限 **50 MB**（自建 Local Bot API Server 为 **2 GB**）；超大 `zip` / 原图请改用 `tg` 或自建 Local Bot API Server。
     - 对大页数画廊（如上百页 E-Hentai 本子）配置 `multi=album` 或 `multi=file` 会按批/逐张连续发送，受限流排队发送较慢，建议长图集优先用 `zip` 或 `tg`。

---

## 二、聊天内直达与作用域

### 直接发送链接（无需命令）
在已启用的私聊或群聊中直接发送：
- **Pixiv 作品链接**（`https://www.pixiv.net/artworks/123456789`）：立即推送该作品。
- **Pixiv 画师链接**（`https://www.pixiv.net/users/123456`）：快捷订阅该画师。

### 私聊、群聊与频道
- **群聊响应**：受全局 `[telegram].require_mention_in_group` 与单群 `/settings` 的「群组命令响应」共同控制；开启要求时需 `@机器人` 或回复机器人消息。
- **频道订阅**：所有订阅管理命令（`/sub*`、`/bsub`、`/brank`、`/brand`、`/esub`、`/list`、`/edit`、`/unsub`）均支持在参数中加入 `ch=<频道ID|@频道用户名>` 远程管理目标频道。发起人须为该频道管理员，且机器人须拥有发消息权限。
- **命令菜单可见性**：
  - Pixiv、Booru、E-Hentai 三个渠道**均可选独立运行**；未启用的渠道（未配 `pixiv.refresh_token` 或 `pixiv.enabled = false`、未配 Booru 站点、禁用 E-Hentai、未配 Telegraph）不会在菜单中注册对应命令，也不启动对应后台引擎。
  - Booru 命令的菜单描述会动态附带当前已配置的站点名，方便输入时直接查看。
  - 仅管理员/Owner 可用的命令只对对应角色注册；执行 `/setadmin` / `/unsetadmin` 后立即刷新目标用户的命令菜单。

---

## 三、订阅管理命令

所有创建命令在 Telegram 菜单中独立展示（保留一键补全和专属语法提示），解析后统一写入同一订阅模型。参数**短写优先**，同时兼容全称与 `>=` 比较符。

### 通用参数速查

| 参数 | 短写（推荐） | 兼容全称 | 适用范围 | 说明 |
| --- | --- | --- | --- | --- |
| 目标频道 | `ch=@mych` / `ch=-100...` | — | 全部订阅命令 | 操作指定频道而非当前聊天 |
| 单图投递 | `single=photo,file` | — | Pixiv / Booru / EH | 覆盖全局默认；多选逗号分隔 |
| 多图投递 | `multi=album,file,zip,tg` | `telegraph` | Pixiv / EH | 覆盖全局默认；多选逗号分隔（Booru 仅单图，拒配 `multi`） |
| 预览清晰度 | `size=orig\|large\|med\|sq` | `original` `medium` `square_medium` | Pixiv | 仅影响 `photo`/`album` 预览清晰度，不影响 `file`/`zip`/`tg` |
| 标签过滤 | `+tag` `-tag` | — | Pixiv / Booru | 多个 `+tag` 命中任一即可；`-tag` 与聊天排除标签优先；支持 `-AI生成` |
| 清除/恢复默认 | `<字段>=-` | — | 仅 `/edit` | 清除某项过滤条件，或将投递覆盖恢复为跟随全局默认 |

> **单边比较符简写**：所有下限型阈值（`v`、`b`、`r`、`s`、`f`）写 `=` 与 `>=` 等价（如 `v=3000` 等价于 `v>=3000`），也支持严格大于 `>`；Pixiv 标签页数上限 `p=10` 等价于 `p<=10`；E-Hentai 页数同时有上下限时用 `p>=N`、`p<=N`（也支持 `p>` / `p<`）。

---

### 1. Pixiv 订阅（配置 `[pixiv].refresh_token` 且 `enabled = true` 时可用）

#### `/sub` — 订阅画师
```text
/sub [ch=...] <画师ID,...> [+tag -tag] [single=...] [multi=...] [size=...]
```
- 支持逗号分隔一次订阅多个画师 ID，同目标重复执行会更新过滤与投递配置。
- 示例：
  ```text
  /sub 123456,789012 +原神 -R-18
  /sub 123456 single=photo,file multi=album,tg size=orig
  ```

#### `/subrank` — 订阅排行榜
```text
/subrank [ch=...] <mode> [+tag -tag] [single=...] [multi=...] [size=...]
```
- 可用 `<mode>`：
  - 常规：`day`、`week`、`month`、`day_male`、`day_female`、`week_original`、`week_rookie`、`day_manga`
  - R-18：`day_r18`、`week_r18`、`week_r18g`、`day_male_r18`、`day_female_r18`
- 默认 `multi=album` 下，榜单中的多页作品仅推送第 1 页封面预览以避免刷屏；如需按多页规则展开全部页面，可显式设置其他 `multi=`（如 `multi=zip`、`multi=tg`、`multi=album,tg`）。
- 示例：
  ```text
  /subrank day -AI生成 multi=album
  /subrank ch=@mych week_original single=photo,file
  ```

#### `/subtag` — 订阅标签热榜
```text
/subtag [ch=...] <单个精确标签> [v=3000] [b=500] [r=0.15] [p=10] [+tag -tag] [single=...] [multi=...] [size=...]
```
- 专属过滤参数：
  - `v`（`views`）：最低浏览量（正整数）
  - `b`（`bookmarks`）：最低收藏量（正整数，可省略）
  - `r`（`rate`）：最低收藏率 = 收藏量 / 浏览量（`0..=1`，如 `0.15` 表示 15%，不能单独使用，须至少设 `v` 或 `b`）
  - `p`（`pages`）：单作品页数上限（正整数，可省略）
  - `v`、`b`、`r` 均省略时默认 `v=3000 r=0.15`；设置多项时须同时满足。
- 示例：
  ```text
  /subtag 原神 v=3000 r=0.15 p=10 -AI生成
  /subtag blue archive b=1000 multi=tg
  ```

---

### 2. Booru 订阅（配置 `[[booru.sites]]` 后可用）

Booru 通用过滤参数：
- `s`（`score`）：最低分数（整数，如 `s=50` / `score>=50`）
- `f`（`fav`）：最低收藏数（整数；**Gelbooru 不支持**，传入会报错提示）
- `r`（`rating`）：分级筛选，逗号分隔（`g`/`general`、`s`/`safe`、`se`/`sensitive`、`q`/`questionable`、`e`/`explicit`）
- 投递：仅支持 `single=photo|file|photo,file`（Booru 帖子均为单图）。

#### `/bsub` — 订阅标签流或排序流
```text
/bsub [ch=...] <site:tags> [o=score|fav|rand] [s=N] [f=N] [r=...] [+tag -tag] [single=...]
```
- `<tags>` 可留空表订阅全站（如 `yandere:`），也可空格分隔多个服务端搜索标签。
- `o`（`order`）：按排序拉取热门/随机帖子（`score`、`fav`、`rand`/`random`；**Gelbooru 不支持 `o=fav`**）。
- 示例：
  ```text
  /bsub yandere:landscape s=50 r=s -sketch
  /bsub danbooru:1girl o=score f=100 single=photo,file
  ```

#### `/brank` — 订阅站点热门榜（收口原 `/brankday`/`week`/`month`）
```text
/brank [ch=...] <site:day|week|month> [s=N] [f=N] [r=...] [+tag -tag] [single=...]
```
- **Gelbooru 不支持**热门榜。
- 示例：
  ```text
  /brank yandere:day r=s
  /brank danbooru:week s=100 single=file
  ```

#### `/brand` — 订阅定时随机推送
```text
/brand [ch=...] <site:间隔> [s=N] [f=N] [r=...] [+tag -tag] [single=...]
```
- 间隔格式：`30m`、`1h`、`2h30m`、`1d` 等。
- 示例：
  ```text
  /brand konachan:2h s=30 r=s
  ```

---

### 3. E-Hentai / ExHentai 订阅（`[ehentai].enabled = true` 时可用）

#### `/esub` — 订阅画廊搜索
```text
/esub [ch=...] <搜索词...> [r=4.5|r>4.5] [p>=N] [p<=N] [cat=...] [single=...] [multi=...]
```
- **原生搜索语法保留**：`<搜索词...>` 原样透传给 E-Hentai 搜索，支持 `-namespace:tag`（如 `-male:yaoi`）、`language:chinese`、`artist:...` 等，**不会**被误解析为客户端标签过滤。
- 专属过滤参数：
  - `r`（`rating`）：最低评分（`2.0..=5.0`，支持 `r=4.5` / `r>=4.5` 与严格大于 `r>4.5`；启用时按 `[ehentai].scan_window_hours` 窗口扫描）
  - `p`（`pages`）：页数范围，支持 `p>=N`、`p>N`、`p<=N`、`p<N`
  - `cat`：分类筛选，逗号分隔（`doujinshi`、`manga`、`artistcg`、`gamecg`、`western`、`nonh`、`imageset`、`cosplay`、`asianporn`、`misc`）
- 投递参数：`single=photo|file|photo,file`、`multi=album|file|zip|tg`（任意非空组合，省略时跟随 `[ehentai]` 全局默认；请求 `tg` 时需已启用 Telegraph）。
- 示例：
  ```text
  /esub female:elf -male:yaoi r=4.5 p>=20 cat=doujinshi multi=tg
  /esub artist:foo multi=zip,tg
  /esub parody:touhou p<=15 multi=album
  ```

---

### 4. 跨渠道统一管理（`/list`、`/edit`、`/unsub`）

#### `/list` — 查看订阅列表
```text
/list [ch=...] [pixiv|booru|eh|<site>]
```
- 按渠道分节渲染，每条订阅显示全局唯一编号 `#<id>`（点击即可复制）、目标、全部过滤条件和单订阅投递覆盖，不再暴露内部编码 key。
- 可加筛选词快速过滤列表（如 `/list eh`、`/list pixiv`、`/list yandere`）。
- 渲染示例（`ParseMode::Html`）：
  ```text
  📋 订阅列表（共 3 条）

  ▎Pixiv
  #12 画师 某某画师（123456）
      过滤：+原神 -AI生成
      投递：单图 photo+file · 多图 album+tg · 清晰度 orig
  #15 标签热榜 原神
      过滤：浏览≥3000 · 收藏率≥15% · 页数≤10 · -AI生成

  ▎E-Hentai
  #21 搜索 female:elf -male:yaoi
      过滤：评分≥4.5 · 页数≥20 · 分类 doujinshi
      投递：多图 tg

  💡 编辑：/edit #12 ...  ·  退订：/unsub #12
  ```

#### `/edit` — 按 `#<id>` 增量修改已有订阅
```text
/edit [ch=...] #<id> <参数...>
```
- **仅更新传入的字段**，未传入的过滤条件与投递设置保持原样；但传入任意 `+tag` / `-tag` 会**整体替换**该订阅的标签过滤列表（如需清空请用 `tags=-`）。若过滤变化导致底层轮询任务键改变，自动重绑任务并保留既有游标进度。
- **清除与恢复默认**：
  - 清除过滤条件：`v=-`、`b=-`、`r=-`、`p=-`（EH 同时清上下限，或 `p>=-` / `p<=-` 单独清）、`s=-`、`f=-`、`tags=-`、`cat=-`
  - 恢复投递为全局默认：`single=-`、`multi=-`、`size=-`
- 示例：
  ```text
  /edit #21 r=4.8 multi=zip,tg
  /edit #21 p=- multi=-
  /edit #12 +白丝 -R-18 single=photo,file
  ```

#### `/unsub` — 统一退订（合并原 6 个退订命令）
```text
/unsub [ch=...] <#id> [#<id2> ...]
/unsub   （不带参数直接回复机器人发出的订阅推送消息）
```
- 支持空格或逗号分隔一次退订多条不同渠道的订阅（如 `/unsub #12 #21` 或 `/unsub #12,#21`）。
- 要求带 `#` 前缀（若输入纯数字，提示改用 `/list` 中的 `#<id>`，防止误把作者 ID 当订阅 ID）。
- 不带参数回复任意一条订阅推送消息，直接取消该条订阅（替代原 `/unsubthis`）。
- 退订 E-Hentai 订阅时自动联动取消该订阅名下的待处理下载队列，并清理无引用的孤儿任务。

---

## 四、按需下载、在线阅读与任务队列

### `/download` — 统一按需下载（合并原 `/edl`，取代 `download_original_threshold`）
```text
/download <链接|作品ID> [out=...] [limit=N]
/download   （不带参数回复包含链接的消息）
```
- **默认投递**：
  - 最终产出为 **1 张静态图** → 默认 `out=file`（发送无损原图文件）
  - 最终产出为 **≥ 2 张静态图**（多页作品、多个作品、集合、E-Hentai 画廊）→ 默认 `out=zip`（打包 ZIP）
- **通过 `out=` 按需覆盖投递方式**（支持任意组合，逗号分隔）：
  - 单图可用：`file`、`photo`、`zip`、`tg`（如 `out=photo,file`、`out=tg`）
  - 多图/集合/画廊可用：`zip`、`file`（逐张原图）、`album`（10 张/批相册）、`tg`（Telegraph 阅读页），例如 `out=file`、`out=zip,tg`、`out=album`
- **支持的链接类型**：
  1. **单作品 / 单帖**（支持一次空格分隔多个）：Pixiv 作品链接 / 纯数字 ID、已配置 Booru 帖子链接。
  2. **集合**（每次限 1 个链接，每组最多 50 张静态图，点按钮续取下一组）：
     - Pixiv 官方 Collections（`pixiv.net/collections/<id>`）
     - Pixiv 画师作品（`pixiv.net/users/<id>`）
     - Pixiv 公开收藏夹（`pixiv.net/users/<id>/bookmarks/artworks`）
     - Pixiv 未筛选标签页（`pixiv.net/tags/<tag>/artworks`）
     - Pixiv 指定日期榜（`pixiv.net/ranking.php?mode=daily|weekly|monthly&date=YYYYMMDD`，唯一支持 `limit=1..=100`，默认 `100`）
     - pixivision 专题文章（`pixivision.net/<lang>/a/<id>`）
     - 已配置的 Danbooru / Moebooru 图池（`.../pools/<id>`、`.../pool/show/<id>`；暂不支持 Gelbooru 图池）
  3. **E-Hentai / ExHentai 画廊**（每次限 1 个链接）：`e-hentai.org/g/<gid>/<token>/` 或 `exhentai.org/g/<gid>/<token>/`。
- 示例：
  ```text
  /download 123456789                 # 单图发原图，多页默认打 ZIP
  /download 123456789 out=file        # 多页作品逐张发无损原图
  /download https://e-hentai.org/g/12345/abcdef1234/ out=zip,tg
  /download https://www.pixiv.net/ranking.php?mode=daily&date=20260101 limit=80
  ```

### `/telegraph` — 快捷生成 Telegraph 阅读页
```text
/telegraph <链接|作品ID> [limit=N]
/telegraph   （不带参数回复包含链接的消息）
```
- 等价于 `/download <链接|作品ID> out=tg [limit=N]` 的快捷入口，支持 **E-Hentai 画廊**、**Pixiv 单作品（含多页漫画）**、以及全部**集合链接与 Booru 图池**。
- 对同一 E-Hentai 画廊先后请求 `/download` 与 `/telegraph` 时，底层共享同一份下载归档，**不重复下载、不重复消耗 GP**。

### `/queue` — 查看异步任务队列（替代原 `/estatus`）
```text
/queue
```
- 统一展示当前聊天活动中的 E-Hentai 下载/上传/发送任务以及集合导出任务进度与最近记录。

---

## 五、聊天设置、状态与管理命令

| 命令 | 说明 |
| --- | --- |
| `/settings` | 交互面板管理当前聊天的敏感内容模糊开关、群组免 `@` 响应、敏感标签与排除标签（支持追加/删减/覆盖/清空；AI 标记 `#AI生成` 参与过滤与遮罩） |
| `/info` | 查看机器人运行状态、订阅/任务数、缓存与日志占用（启用 EH 时附带最近 24h / 7d 流量与 GP 消耗） |
| `/help` | 按当前已启用渠道动态生成帮助：顶部命令速览 + 各渠道详细参数折叠块（`<blockquote expandable>`） |
| `/cancel` | 取消当前进行中的 `/settings` 输入会话 |
| `/enablechat [chat_id]` / `/disablechat [chat_id]` | 全局管理员或当前群管理员启用/禁用聊天（不受禁用群拦截和 `@` 要求限制） |
| `/setadmin` / `/unsetadmin` | 仅 Owner 管理全局 Bot Admin（支持 `user_id`、`@username` 或回复真人消息），变更后立即刷新目标用户命令菜单 |

---

## 六、配置概览与 `v0.x → v1.0` 升级说明

完整配置项含义、类型、默认值、可选值与旧键迁移全表见 **[配置手册](configuration.md)**。

### 配置段职责一览
```toml
[telegram]          # bot_token, owner_id, bot_mode, api_url, require_mention_in_group
[database]          # url
[logging]           # level, dir
[scheduler]         # 全局调度、缓存与 export_max_retry_count (默认 10)
[content]           # 全局默认 sensitive_tags
[pixiv]             # 认证、清晰度、轮询与标签扫描参数、default_single=["photo"]、default_multi=["album"]
[booru]             # sites、窗口与排行参数、default_single=["photo"]
[ehentai]           # 站点、Cookie、分辨率、限流与并发、default_single=["photo"]、default_multi=["zip"]
[telegraph]         # access_token, auto_create_account（完全独立于 [ehentai]）
[image_upload]      # provider ("pixi" | "catbox" | "s3" | "ipfs3") 与各图床子段
```

### Docker `latest` / `latest-beta` 零停机升级保障
1. **只读 `config.toml` 自动适配**：启动时通过独立的 `legacy_v0` 适配模块在内存中将旧 TOML 键与旧 `PIX__*` 环境变量无损翻译为 v1.0 配置，不会因为只读挂载崩溃；若新旧键同时存在且值冲突则明确报错。用户可随时运行 `pixivbot migrate-config config.toml --in-place`（自动生成 `.bak` 备份）将宿主机配置文件永久升级为 v1.0 格式。
2. **数据库热备份 + 原地自动迁移**：检测到旧库待执行 v1 迁移时，先通过 SQLite 原生 `VACUUM INTO` 生成事务一致的 `pixivbot.db.pre-v1.bak` 备份（兼容 WAL 模式），再通过 `ALTER TABLE` 原地迁移所有老订阅、游标进度与历史记录，保证不丢订阅、不重复刷屏。
