# PixivBot v1.0 配置手册

本文档列出 **PixivBot v1.0** 的全部配置项、类型、默认值、可选值与校验规则，以及环境变量覆盖方式与 `v0.x → v1.0` 迁移对照。

---

## 加载机制与环境变量覆盖

1. **配置来源与优先级**：环境变量 > `config.toml`（可选）> 代码内置默认值。
2. **环境变量映射规则**：统一前缀 `PIX`，使用双下划线 `__` 分隔嵌套层级，大小写不敏感。
   - 例：`[telegram].bot_token` → `PIX__TELEGRAM__BOT_TOKEN`
   - 例：`[pixiv].ranking_execution_time` → `PIX__PIXIV__RANKING_EXECUTION_TIME`
   - 例：`[image_upload.ipfs3].gateway_url` → `PIX__IMAGE_UPLOAD__IPFS3__GATEWAY_URL`
3. **敏感文件提示**：本地 `config.toml` 含 Bot Token、Pixiv 刷新令牌、图床密钥与站点 Cookie，已在 `.gitignore` 中排除，切勿提交到仓库。

---

## 1. `[telegram]` — Telegram Bot 接入与访问控制

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `bot_token` | string | **必填** | BotFather 颁发的 Token | Telegram Bot API Token |
| `owner_id` | int64 | 未设置 | Telegram 用户数字 ID | 最高权限 Owner ID。**公网部署强烈建议显式配置**；留空时首位与机器人交互的真人用户会自动成为 Owner |
| `bot_mode` | string | `"private"` | `"private"` / `"public"` | 新聊天默认状态：`private` 需管理员 `/enablechat` 后可用，`public` 默认启用 |
| `api_url` | string | 未设置 | 合法 HTTP/HTTPS URL | 自定义 Bot API 服务端地址（如自建 Local Bot API Server，用于突破官方 50 MB 文件限制至 2 GB）；留空直连 `https://api.telegram.org` |
| `require_mention_in_group` | bool | `true` | `true` / `false` | 群聊默认是否要求 `@bot` 或回复才响应；单个群可在 `/settings` 中单独覆盖 |

---

## 2. `[database]` — 数据库连接

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `url` | string | **必填** | SQLite 连接串，如 `"sqlite:./data/pixivbot.db?mode=rwc"` | SeaORM 数据库连接 URL，启动时自动执行迁移 |

---

## 3. `[logging]` — 日志输出

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `level` | string | `"info"` | `"error"` / `"warn"` / `"info"` / `"debug"` / `"trace"` | 日志级别（也可被 `RUST_LOG` 覆盖）；未知值回退为 `"info"` |
| `dir` | string | `"data/logs"` | 目录路径 | 日志文件写入目录（写入 `pixivbot.log`，同时输出到 stdout） |

---

## 4. `[scheduler]` — 全局调度、缓存与通用重试

仅包含跨渠道共享的调度与缓存参数（Pixiv 专属项已归位 `[pixiv]`）：

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `tick_interval_sec` | uint64 | `30` | 正整数（秒） | 各调度引擎检查到期任务的心跳间隔 |
| `cache_dir` | string | `"data/cache"` | 目录路径 | 图片与 E-Hentai 归档本地缓存根目录 |
| `cache_retention_days` | uint64 | `7` | 整数（天） | 图片缓存文件保留天数，过期自动清理 |
| `max_retry_count` | int32 | `3` | 整数（`<= 0` 表示不重试） | 常规推送失败的最大重试次数 |
| `export_max_retry_count` | uint8 | `10` | `0..=255`（`0` 禁用重试） | 集合导出 / 异步发布批次的额外重试次数（独立默认值，不再依赖 `[ehentai].max_retry_count`） |

---

## 5. `[content]` — 全局共享内容设置

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `sensitive_tags` | string[] | `["R-18", "R-18G", "NSFW"]` | 标签字符串数组 | 新建聊天时的默认敏感标签列表（开启模糊后匹配这些标签会加 spoiler）；每个聊天后续可通过 `/settings` 独立修改 |

> 原 `content.image_size` 已迁至 `[pixiv].image_size`；原 `content.download_original_threshold` 已移除，改由 `/download ... out=file|zip` 按需指定。

---

## 6. `[pixiv]` — Pixiv 渠道配置（可选）

收拢所有 Pixiv 专属认证、推送与轮询参数。**Pixiv 与 Booru、E-Hentai 平等可选**：未配置 `refresh_token` 或设置 `enabled = false` 时，自动跳过 Pixiv 登录与调度引擎，并隐藏 `/sub`、`/subrank`、`/subtag` 命令，机器人可单独运行 Booru / E-Hentai 渠道。

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `true` | `true` / `false` | 是否启用 Pixiv 渠道；设为 `false` 时即使保留了 `refresh_token` 也会彻底禁用 Pixiv |
| `refresh_token` | string | 未设置 | Pixiv OAuth Refresh Token | Pixiv 客户端认证令牌；留空或省略 `[pixiv]` 段时视为未启用 Pixiv；填写了无效 token 启动登录仍会显式报错 |
| `image_size` | string | `"large"` | `"original"` / `"large"` / `"medium"` / `"square_medium"` | 推送 `photo`/`album` 预览图时的默认图片清晰度；不影响 `file`/`zip`/`telegraph`（始终拉取原图）；可被单订阅 `size=` 覆盖 |
| `default_single` | string[] | `["photo"]` | 非空数组，元素取 `"photo"` / `"file"` | Pixiv 订阅单图（1 张静态图）的默认投递组合；可被单订阅 `single=` 覆盖 |
| `default_multi` | string[] | `["album"]` | 非空数组，元素取 `"album"` / `"file"` / `"zip"` / `"telegraph"` | Pixiv 订阅多图（≥ 2 张静态图）的默认投递组合；可被单订阅 `multi=` 覆盖 |
| `min_interval_sec` | uint64 | `7200` | 秒（建议 `<= max_interval_sec`） | 画师订阅随机轮询间隔下限（默认 2 小时） |
| `max_interval_sec` | uint64 | `10800` | 秒 | 画师订阅随机轮询间隔上限（默认 3 小时） |
| `ranking_execution_time` | string | `"19:00"` | 本地时间 `"HH:MM"` | 每日排行榜订阅的固定执行时刻 |
| `author_name_update_time` | string | `"21:00"` | 本地时间 `"HH:MM"` | 每日同步已订阅画师最新昵称的执行时刻 |
| `tag_window_days` | uint16 | `7` | 正整数（`> 0`，天） | 标签热榜（`/subtag`）的作品观察窗口及推送历史保留窗口 |
| `tag_scan_target_hours` | uint16 | `12` | 正整数（`> 0`，小时） | 标签热榜单轮扫描覆盖目标时长，用于自适应计算下次轮询间隔 |
| `tag_scan_pages` | uint32 | `3` | 正整数（`> 0`） | 标签热榜单次执行最多翻页抓取的搜索页数 |
| `tag_scan_min_interval_minutes` | uint16 | `5` | 正整数（`> 0`，分钟） | 标签热榜轮询间隔下限 |
| `tag_scan_max_interval_minutes` | uint16 | `1440` | 正整数（`>= tag_scan_min_interval_minutes`，分钟） | 标签热榜轮询间隔上限（默认 24 小时） |

---

## 7. `[booru]` 与 `[[booru.sites]]` — Booru 渠道配置（可选）

不配置任何 `[[booru.sites]]` 时，自动关闭 Booru 调度器并隐藏 Booru 命令。

### `[booru]` 全局参数

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `default_single` | string[] | `["photo"]` | 非空数组，元素取 `"photo"` / `"file"` | Booru 订阅默认单图投递组合；可被单订阅 `single=` 覆盖（Booru 帖子仅单图，无 `default_multi`） |
| `grace_window_hours` | uint64 | `48` | 小时 | 带分数/收藏门槛的标签订阅回看宽限窗口，允许新帖在窗口内涨分达标后补推 |
| `ranking_top_n` | uint32 | `20` | 正整数 | 排序榜/热门榜每次拉取的帖子上限 |
| `ranking_pushed_cap` | usize | `500` | 正整数 | 榜单/随机订阅每条去重记录保留的最大帖子 ID 数量 |
| `hot_posts_cap` | usize | `500` | 正整数 | 宽限窗口内已推帖子去重记录的最大保留条数 |

### `[[booru.sites]]` 站点数组（可重复多段）

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `name` | string | **必填** | 唯一站点短名（不区分大小写，内部转小写） | 命令中使用的站点标识（如 `yandere`、`danbooru`），不能包含空格、`:`、`=` |
| `engine_type` | string | **必填** | `"moebooru"` / `"danbooru"` / `"gelbooru"` | 站点 API 引擎类型（决定支持的过滤项、热门榜与图池路由） |
| `base_url` | string | **必填** | 合法 HTTP/HTTPS URL | 站点根地址（如 `"https://yande.re"`） |
| `username` | string | 未设置 | 字符串 | 可选 API 认证用户名（Danbooru/Moebooru/Gelbooru 鉴权用） |
| `api_key` | string | 未设置 | 字符串 | 可选 API Key / 密码哈希 |
| `min_interval_sec` | uint64 | `1800` | 秒 | 该站点订阅随机轮询间隔下限（默认 30 分钟） |
| `max_interval_sec` | uint64 | `3600` | 秒 | 该站点订阅随机轮询间隔上限（默认 1 小时） |
| `page_limit` | uint32 | `20` | 正整数 | 单次轮询拉取的帖子页大小 |
| `bypass` | table | 未设置 | `{ mode = "flaresolverr", endpoint = "...", max_timeout_ms = 60000, session = "..." }` | 可选 Cloudflare 绕过代理（仅覆盖 API 请求，不含图片 CDN）；`max_timeout_ms` 默认 `60000`，`session` 可选 |

---

## 8. `[ehentai]` — E-Hentai / ExHentai 渠道配置（可选）

默认启用公开的 `e-hentai`；设为 `enabled = false` 可完全关闭 EH 调度器与命令。

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `enabled` | bool | `true` | `true` / `false` | 是否启用 E-Hentai / ExHentai 功能 |
| `site` | string | `"e-hentai"` | `"e-hentai"` / `"exhentai"` | 目标站点；`exhentai` 须同时配置全部 3 项 Cookie |
| `ipb_member_id` | string | 未设置 | Cookie 值 | 登录态 Cookie（`exhentai` 必填，`e-hentai` 推荐用于归档下载） |
| `ipb_pass_hash` | string | 未设置 | Cookie 值 | 登录态 Cookie（`exhentai` 必填） |
| `igneous` | string | 未设置 | Cookie 值 | `exhentai` 专用 Cookie（`exhentai` 必填） |
| `subscription_resolution` | string | `"1280x"` | `"780x"` / `"980x"` / `"1280x"` / `"original"` | 订阅下载使用的归档分辨率（重采样不可用时受 GP 与大小限制回退原图；不支持 Donor 分辨率） |
| `download_resolution` | string | `"1280x"` | `"780x"` / `"980x"` / `"1280x"` / `"original"` | 按需 `/download` 与 `/telegraph` 使用的归档分辨率 |
| `default_single` | string[] | `["photo"]` | 非空数组，元素取 `"photo"` / `"file"` | 单页画廊的默认投递组合；可被单订阅 `single=` 覆盖 |
| `default_multi` | string[] | `["zip"]` | 非空数组，元素取 `"album"` / `"file"` / `"zip"` / `"telegraph"` | 多页画廊的默认投递组合；可被单订阅 `multi=` 覆盖（含 `"telegraph"` 时需配置 `[telegraph]`） |
| `min_interval_sec` | uint64 | `1800` | 秒 | 订阅搜索随机轮询间隔下限（默认 30 分钟） |
| `max_interval_sec` | uint64 | `3600` | 秒 | 订阅搜索随机轮询间隔上限（默认 1 小时） |
| `max_push_per_tick` | usize | `3` | 正整数 | 单订阅每次轮询最多入队的画廊数量，超出部分持久化等待下轮消化 |
| `max_retry_count` | uint8 | `10` | `0..=255`（`0` 禁用重试） | 单个 EH 任务（下载/上传/回写）的额外重试次数，退避从 2 分钟翻倍至上限 24 小时 |
| `scan_window_hours` | uint64 | `48` | 小时 | 带评分过滤（`r=`/`r>`）订阅的回看窗口时长 |
| `download_rate_limit_gb` | uint64 | `7` | GiB | 滚动窗口内的归档下载流量上限 |
| `download_rate_window_hours` | uint64 | `168` | 小时 | 流量限额滚动窗口时长（默认 7 天） |
| `max_archive_size_mb` | uint64 | `300` | MiB（`0` 不限制） | 登录态单本归档预估体积上限，超限直接失败不扣 GP 也不重试 |
| `max_archive_gp_cost` | uint64 | `0` | GP（`0` 仅允许免费/0 GP/已解锁） | 单本归档允许消耗的最大 GP，超限直接永久失败 |
| `gp_rate_limit` | uint64 | `0` | GP（`0` 不设滚动总额上限） | 滚动窗口内累计允许消耗的总 GP 预算 |
| `gp_rate_window_hours` | uint64 | `24` | 小时（运行时最小钳制为 `1`） | GP 预算滚动窗口时长 |
| `download_poll_interval_sec` | uint64 | `60` | 秒（运行时最小钳制为 `10`） | 下载/上传/发送/清理 worker 空闲轮询间隔 |
| `archive_download_concurrency` | usize | `1` | 正整数（`>= 1`） | 单个登录态归档下载使用的最大 HTTP Range 分片并发连接数 |
| `background_download_enabled` | bool | `true` | `true` / `false` | 是否启用后台慢速归档下载通道，避免大本子阻塞主队列 |
| `background_download_concurrency` | usize | `2` | 正整数 | 后台下载 worker 并发数 |
| `background_download_max_attempts` | uint8 | `6` | 整数 | 后台下载通道的最大尝试次数 |
| `pushed_cap` | usize | `500` | 正整数 | 每条 EH 订阅记住的已推 GID 去重上限 |
| `publish_concurrency` | usize | `2` | 整数（运行时钳制为 `1..=10`） | 同时投递到 Telegram 的最大并发任务数（仍统一受 `ThrottledBot` 限流） |
| `publish_timeout_sec` | uint64 | `600` | 秒（运行时钳制为 `1..=86400`） | 单次投递的整体超时截止时间与陈旧任务接管阈值 |

> 若配置了 `default_multi` 包含 `"telegraph"`，须同时在 `[telegraph]` 中配置 `access_token` 或 `auto_create_account = true`。

---

## 9. `[telegraph]` — 共享 Telegraph 发布配置（可选）

完全独立于 `[ehentai]`，供全渠道的 `multi=tg`、`/telegraph` 与 `/download ... out=tg` 共享。

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `access_token` | string | 未设置 | Telegraph API `access_token`（可通过 `https://api.telegra.ph/createAccount` 申请） | 持久化 Telegraph 账号令牌；推荐使用，重启后仍可编辑历史页面（ipfS3 延迟回写也依赖稳定账号） |
| `auto_create_account` | bool | `false` | `true` / `false` | 当 `access_token` 未设置时，是否在启动时自动创建临时 Telegraph 账号；设为 `false` 且无 token 时禁用 Telegraph 功能 |

---

## 10. `[image_upload]` — Telegraph 图床后端配置

Telegraph 页面中的图片需托管到外部图床；仅当 Telegraph 启用（或需执行残留 multipart 清理）时初始化。

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `provider` | string | `"pixi"` | `"pixi"` / `"catbox"` / `"s3"` / `"ipfs3"` | 图床提供商选择 |

### `[image_upload.catbox]`（当 `provider = "catbox"` 时使用）

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `api_url` | string | `"https://catbox.moe/user/api.php"` | 合法 HTTP/HTTPS URL（无 query/fragment/userinfo） | Catbox 上传接口地址 |
| `userhash` | string | 未设置 | Catbox Userhash | 可选账号凭证；留空为匿名上传（后续无法通过 API 删除） |

### `[image_upload.s3]`（当 `provider = "s3"` 时必填）

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `endpoint_url` | string | **必填** | 合法 HTTP/HTTPS URL | S3 兼容接口地址（如 Cloudflare R2 / MinIO / AWS S3） |
| `bucket` | string | **必填** | 存储桶名 | 目标 Bucket |
| `region` | string | **必填** | 区域字符串（R2 可填 `"auto"`） | S3 Region |
| `access_key_id` | string | **必填** | Access Key ID | S3 认证 Key |
| `secret_access_key` | string | **必填** | Secret Access Key | S3 认证密钥 |
| `public_base_url` | string | **必填** | 合法 HTTP/HTTPS URL | 公网读取访问前缀（拼出 `{public_base_url}/{key}`） |
| `key_prefix` | string | `""` | 对象键前缀（如 `"media"`） | 上传对象路径前缀 |
| `path_style` | bool | `true` | `true` / `false` | 是否使用 Path-Style URL（MinIO/R2 通常为 `true`） |
| `request_timeout_sec` | uint64 | `300` | 正整数（`>= 1`，秒） | 单次存储 HTTP 请求超时时间 |
| `multipart_image_threshold_mb` | uint64 | `8` | MiB（`0` 禁用单图分片上传） | 单张图片体积 `>=` 该阈值时启用 Multipart 分片上传，小于则走 `PutObject` |
| `multipart_part_size_mb` | uint64 | `8` | `5..=5120`（MiB） | Multipart 单分片大小（已有未完成续传保持原分片大小） |

### `[image_upload.ipfs3]`（当 `provider = "ipfs3"` 时必填）

`ipfS3` 是位于 IPFS（Kubo）前的 S3 兼容网关，上传后通过响应 `ETag` 返回对象 CID，读取走任意 IPFS 网关（不可启用服务端加密 SSE-S3/SSE-C）。

| 配置项 | 类型 | 默认值 | 可选值 / 约束 | 说明 |
| --- | --- | --- | --- | --- |
| `endpoint_url` | string | **必填** | 合法 HTTP/HTTPS URL | ipfS3 S3 API 地址 |
| `bucket` | string | **必填** | 存储桶名 | 目标 Bucket |
| `region` | string | **必填** | 区域字符串 | S3 Region |
| `access_key_id` | string | **必填** | Access Key ID | 认证 Key |
| `secret_access_key` | string | **必填** | Secret Access Key | 认证密钥 |
| `gateway_url` | string | **必填** | 合法 HTTP/HTTPS URL | 最终公网 IPFS 网关前缀（如 `"https://ipfs.io/ipfs"`），访问链接为 `{gateway_url}/{CID}` |
| `preview_gateway_url` | string | 未设置 | 合法 HTTP/HTTPS URL | 可选高速预览网关；设置且不同于 `gateway_url` 时，先用该网关创建 Telegraph 页面供 Telegram Instant View 抓取，再延迟回写为 `gateway_url`（v1.0 对所有渠道 Telegraph 生效） |
| `preview_rewrite_delay_sec` | uint64 | `600` | 秒 | 触发通用 `TelegraphRewriteWorker` 改写为 `gateway_url` 的延迟秒数 |
| `key_prefix` | string | `""` | 字符串 | 对象键前缀 |
| `path_style` | bool | `true` | `true` / `false` | 是否使用 Path-Style URL |
| `request_timeout_sec` | uint64 | `300` | 正整数（`>= 1`，秒） | 单次存储 HTTP 请求超时时间 |
| `multipart_image_threshold_mb` | uint64 | `8` | MiB（`0` 禁用单图分片） | 单图启用 Multipart 分片上传的阈值 |
| `multipart_part_size_mb` | uint64 | `8` | `5..=5120`（MiB） | Multipart 分片大小 |
| `warm_public_gateway_after_upload` | bool | `false` | `true` / `false` | 上传完成后异步向 `gateway_url/{CID}` 发送非阻塞 HEAD 请求预热公共网关缓存 |
| `zip_extract_enabled` | bool | `true` | `true` / `false` | 启用 ipfS3 的 `decompress-zip` 扩展，支持整包 ZIP 一次上传解压并返回各图片 CID；服务端不支持时自动回退逐图上传 |

---

## 11. `v0.x → v1.0` 配置迁移说明

### 自动兼容与升级工具
- **只读挂载直接升级（无需停机改文件）**：启动时由隔离模块 `legacy_v0` 自动在内存中将下列旧配置键和对应旧 `PIX__*` 环境变量映射到 v1.0 结构，并输出 `WARN` 提示；若同一配置项同时存在新旧键且值冲突，则启动报错以避免静默覆盖。
- **宿主机配置一键升级**：
  ```bash
  pixivbot migrate-config ./config.toml --in-place          # 自动生成 config.toml.bak 并原地更新
  pixivbot migrate-config ./config.toml -o config.v1.toml   # 输出到新文件
  ```

### 旧键映射全表

| v0.x 旧键 | v1.0 新键 | 行为说明 |
| --- | --- | --- |
| `content.image_size` | `pixiv.image_size` | 自动映射到 `[pixiv]` |
| `content.download_original_threshold` | 已移除 | 自动忽略并打 `WARN`；改用 `/download ... out=file\|zip` |
| `scheduler.min_task_interval_sec` | `pixiv.min_interval_sec` | 自动映射到 `[pixiv]` |
| `scheduler.max_task_interval_sec` | `pixiv.max_interval_sec` | 自动映射到 `[pixiv]` |
| `scheduler.ranking_execution_time` | `pixiv.ranking_execution_time` | 自动映射到 `[pixiv]` |
| `scheduler.author_name_update_time` | `pixiv.author_name_update_time` | 自动映射到 `[pixiv]` |
| `scheduler.pixiv_tag_window_days` | `pixiv.tag_window_days` | 自动映射到 `[pixiv]` |
| `scheduler.pixiv_tag_scan_target_hours` | `pixiv.tag_scan_target_hours` | 自动映射到 `[pixiv]` |
| `scheduler.pixiv_tag_scan_pages` | `pixiv.tag_scan_pages` | 自动映射到 `[pixiv]` |
| `scheduler.pixiv_tag_scan_min_interval_minutes` | `pixiv.tag_scan_min_interval_minutes` | 自动映射到 `[pixiv]` |
| `scheduler.pixiv_tag_scan_max_interval_minutes` | `pixiv.tag_scan_max_interval_minutes` | 自动映射到 `[pixiv]` |
| `scheduler.collection_max_retry_count` | `scheduler.export_max_retry_count` | 自动重命名；未设置时独立默认 `10` |
| `ehentai.telegraph_access_token` | `telegraph.access_token` | 自动映射到 `[telegraph]` |
| `ehentai.send_archive` + `ehentai.upload_telegraph` | `ehentai.default_multi` | 组合映射为 `["zip"]` / `["telegraph"]` / `["zip", "telegraph"]`；若旧配置 `upload_telegraph = true` 且未配置 `[telegraph]`，自动补全 `telegraph.auto_create_account = true` |
