# Architecture

`src/main.rs` handles the `migrate-config` CLI subcommand early, loads configuration (with `legacy_v0` translation), creates a pre-v1 SQLite `VACUUM INTO` backup when needed, runs SeaORM migrations, constructs optional channel clients (`Option<PixivClient>`, `Arc<BooruSiteRegistry>`, `Option<Arc<EhClient>>`) and shared Telegraph/image-upload services, and starts the Telegram bot and enabled background workers.

```mermaid
flowchart LR
    Config["src/config (mod, delivery, legacy_v0, migrate_cli)"] --> Main["src/main.rs"]
    Main --> Backup["Pre-v1 VACUUM INTO backup + Migrator"]
    Backup --> Repo["Repo / SQLite"]
    Telegram --> Bot["Bot handlers, HTML UI & access checks"]
    Bot --> Repo
    Scheduler["Channel engines, CollectionEngine & RewriteWorkers"] --> Repo
    Bot --> Clients["Optional Pixiv / Booru / EH clients"]
    Scheduler --> Clients
    Bot --> Notifier["Notifier (MarkdownV2 captions & batching)"]
    Scheduler --> Notifier
    Scheduler --> MediaPublish["media_publish (Telegraph & image uploaders)"]
    Bot --> MediaPublish
    Notifier --> Downloads["Downloader / file cache"]
    Notifier --> Telegram
    MediaPublish --> Telegram
```

| Module | Responsibility |
| --- | --- |
| `src/config/{mod,delivery,legacy_v0,migrate_cli}.rs` | Typed v1.0 config loading (`PIX__*` env + list normalization), `SingleDelivery`/`MultiDelivery` enums, in-memory v0.x compatibility adapter, and comment-preserving `migrate-config` CLI |
| `src/bot` | Converged commands, dynamic channel/role menus, middleware access checks, `ParseMode::Html` replies, `/settings` dialogues, link handler, callbacks, and `Notifier` delivery |
| `src/bot/handlers/export.rs` | Unified on-demand `/download out=...` and `/telegraph` routing across single works, collections, and EH galleries |
| `src/scheduler` | Optional Pixiv/Booru/EH polling engines, multi-surface delivery, `CollectionEngine`, shared `telegraph_publish`, and `TelegraphRewriteWorker` |
| `src/db` | Entities, unified `subscriptions` model (`filter_tags`, `filter_config`, `delivery`, `latest_data`), `telegraph_rewrites`, transactional `Repo`, and pre-v1 `backup.rs` (`VACUUM INTO`) |
| `migration` | Ordered SeaORM schema and data migrations applied in place at startup |
| `pixiv_client`, `booru_client`, `eh_client` | Service protocols, authentication, parsing, and transport |
| `media_publish` | Shared `TelegraphClient`, `TelegraphPublisher`, and image-hosting backends (`pixi`, `catbox`, `s3`, `ipfs3` with multipart resume and preview-gateway rewriting) |
| `src/pixiv`, `src/booru`, `src/cache` | Application client wiring, downloads, pool fetching, ugoira conversion, and cached files |

## Startup, configuration compatibility, and storage

- **Optional channels**: `PixivClient` is constructed as `Option<PixivClient>` (only initialized when `pixiv.enabled = true` and `pixiv.refresh_token` is non-empty), mirroring `BooruSiteRegistry` and `Option<Arc<EhClient>>`. Disabled channels skip spawning their scheduler engines and omit their commands from Telegram menus.
- **Zero-downtime v0.x upgrade**: `src/config/legacy_v0.rs` translates legacy v0.x TOML keys and `PIX__*` env vars into v1.0 config in memory with warnings (rejecting conflicting new+legacy keys), so read-only container mounts upgrade cleanly. `pixivbot migrate-config` (`src/config/migrate_cli.rs`) rewrites host config files in place (with `.bak`) using `toml_edit` while preserving comments.
- **Pre-v1 backup & unified subscriptions**: Before `Migrator::up()`, `src/db/backup.rs` inspects SQLite file databases for pre-v1 schemas and executes `VACUUM INTO` to a temporary file before atomically renaming to `<db>.pre-v1.bak` (WAL-safe and idempotent). All channel subscriptions share one `subscriptions` table with `filter_tags` (`TagFilter`), `filter_config` (`Option<SubscriptionFilter>`), `delivery` (`DeliveryPreference`), and `latest_data` (`Option<SubscriptionState>`).

## Pixiv and Booru subscriptions

Pixiv author, ranking, and tag engines run only when `Option<PixivClient>` is `Some`. Static single-image works resolve per-subscription or channel-default `SingleDelivery` (`photo`, `file`), while multi-page static works use `deliver_pixiv_multi_static_images` to execute any non-empty combination of `MultiDelivery` (`album`, `file`, `zip`, `telegraph`). Ugoira animations continue converting to MP4 independently of static delivery preferences.

Author subscriptions track new works per author. Tag subscriptions share a search cursor by query and queue works that reach each subscription's filter thresholds (`PixivTagFilter`). Searches advance one Japan Standard Time day at a time, checkpointing the date, offset, and monotonic publication timestamp together. Each batch's wait is `covered_seconds × target_seconds / (window_seconds + target_seconds)`, accounting for works published during the scan and clamped to the configured polling interval bounds.

Author and tag deliveries share per-chat work history. A chat lock covers reading progress, sending the work, saving acknowledgements, and expiry cleanup. History and completed tag deliveries expire by publication time outside the configured observation window, after pending deliveries and author cursors release them. Each Telegram media group batch contains at most 10 images (`MAX_PER_GROUP`); successful page indices and the batch's reply mapping commit together. Ranking deliveries retain separate progress. Telegram acknowledgements lost before a database commit can cause the last batch to be retried.

Booru sites share a registry of configured clients (`Arc<BooruSiteRegistry>`). Tag subscriptions process pending queues before advancing their cursors; tasks whose subscriptions all have pending queues skip fetching. Grace/ranking work is bounded per tick. Subscription filters (`BooruFilter`) and `BooruTaskKey` values determine which polling work can be shared. Single-image Booru posts support `SingleDelivery` (`photo`, `file`) while videos send directly.

## On-demand export, CollectionEngine, and generic Telegraph rewrites

`src/bot/handlers/export.rs` handles `/download [out=...]` and `/telegraph` uniformly across single Pixiv/Booru works, multi-item collections, and E-Hentai galleries:

- **Single/direct media** downloads originals and fans out across the requested output surfaces (`photo`, `file`, `album`, `zip`, `tg`).
- **Collections** (Pixiv collections/authors/bookmarks/tags/dated rankings, pixivision articles, Danbooru/Moebooru pools) enqueue durable jobs in `collection_jobs` with a JSON `outputs` list (`Vec<MultiDelivery>`). `CollectionEngine` (`src/scheduler/collection_engine/{mod,delivery}.rs`) claims batches of up to 50 static images, prepares ZIP/Telegraph artifacts before sending so upload retries do not duplicate delivered surfaces, and delivers every requested surface (`album`, `file`, `zip`, `telegraph`) with "next batch" continuation callbacks.
- **Shared Telegraph publishing & delayed rewrites**: `src/scheduler/telegraph_publish.rs` uploads images via `TelegraphPublisher` (`media_publish`) and creates Telegraph pages. When `image_upload.provider = "ipfs3"` configures a distinct `preview_gateway_url`, non-EH callers (Pixiv subscriptions, `CollectionEngine`, direct `/download`/`/telegraph`) persist rewrite jobs into the generic `telegraph_rewrites` table, which `TelegraphRewriteWorker` (`src/scheduler/telegraph_rewrite_worker.rs`) drains after `preview_rewrite_delay_sec` to rewrite page image URLs to the public IPFS gateway.

## EH pipeline

```mermaid
flowchart LR
    Requests["Subscriptions / direct commands"] --> Deliveries["Chat deliveries (delivery_modes)"]
    Deliveries --> Jobs["Shared gallery jobs"]
    Jobs --> Download["Download worker (main & background)"]
    Download --> Archive["Cached archive"]
    Archive --> Upload["Image upload / Telegraph"]
    Archive --> Publish["Publish worker (ZIP / media / Telegraph)"]
    Upload --> Publish
    Publish --> Ledger["Chat delivery history"]
    Publish --> EhRewrite["EhTelegraphRewriteWorker"]
    Jobs --> Cleanup["Cleanup maintenance"]
    Cleanup --> Abort["Abort remote multipart upload"]
    Abort --> Files["Remove local artifacts"]
```

Jobs share work for the same gallery, download mode, resolution, and source fingerprint. Deliveries persist resolved `EhDeliveryModes` (`eh_download_queue.delivery_modes`) and track each surface independently via `archive_sent_at`, `media_sent_at` (for extracted `photo`/`file`/`album` sends), and `telegraph_sent_at`, mirrored into `eh_gallery_push_ledger` in one transaction per surface. Direct `/download` and `/telegraph` requests reuse existing gallery archives and Telegraph results when the variant matches.

Completed ipfS3 results with CIDs can be reused when the source fingerprint matches. Generation checks prevent older workers from replacing newer job or result state. Background download, upload, rewrite, and cleanup claims remain durable across restarts.

Cleanup retains artifacts while consumers still need either ZIP archives or extracted media surfaces. Remote multipart uploads are aborted before their local recovery files are removed. GP spending and completed-download volume use append-only ledgers, so job reuse and deletion do not rewrite usage history.

Archive selection, size estimates, and GP checks follow the [archiver page reference](eh-archiver-page-reference.md).
