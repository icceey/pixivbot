//! Shared short/long parameter parser for all subscription creation commands and `/edit`.

use crate::config::delivery::dedup_preserving_order;
use crate::config::{ImageSize, MultiDelivery, SingleDelivery};
use crate::db::types::{
    BooruFilter, DeliveryPreference, EhFilter, OrderbyKind, PixivTagFilter, TagFilter,
};
use booru_client::BooruRating;
use eh_client::EhCategory;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PatchValue<T> {
    Set(T),
    Clear,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct DeliveryParseOpts {
    pub allow_multi: bool,
    pub allow_size: bool,
    pub allow_clear: bool,
    pub has_telegraph: bool,
}

/// Extract an optional `ch=<target>` / `channel=<target>` token anywhere in `args`.
pub(super) fn extract_channel(args: &str) -> Result<(Option<&str>, Vec<&str>), String> {
    let mut channel: Option<&str> = None;
    let mut remaining = Vec::new();

    for token in args.split_whitespace() {
        if let Some((key, value)) = token.split_once('=') {
            if key.eq_ignore_ascii_case("ch") || key.eq_ignore_ascii_case("channel") {
                if value.is_empty() {
                    return Err("ch= 不能为空（例：ch=@mych 或 ch=-1001234567890）".to_string());
                }
                if channel.replace(value).is_some() {
                    return Err("ch= 参数不能重复指定".to_string());
                }
                continue;
            }
        }
        remaining.push(token);
    }

    Ok((channel, remaining))
}

/// Split a token into `(key, operator, value)` checking `>=`/`<=` before `=`/`>`/`<`.
pub(super) fn split_key_op_val(token: &str) -> Option<(&str, &str, &str)> {
    let op_idx = token.find(['=', '>', '<'])?;
    if op_idx == 0 {
        return None;
    }
    let key = &token[..op_idx];
    let rest = &token[op_idx..];
    for op in [">=", "<=", "=", ">", "<"] {
        if let Some(val) = rest.strip_prefix(op) {
            return Some((key, op, val));
        }
    }
    None
}

/// Heuristic for recognizing mistyped `key=val` / `key>=val` options in commands
/// that also accept free-form positional words (e.g. `/subtag`, `/bsub`, `/download`).
pub(in crate::bot::handlers) fn looks_like_option_token(token: &str) -> bool {
    split_key_op_val(token)
        .is_some_and(|(key, _, _)| key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DeliveryPatch {
    pub single: Option<PatchValue<Vec<SingleDelivery>>>,
    pub multi: Option<PatchValue<Vec<MultiDelivery>>>,
    pub image_size: Option<PatchValue<ImageSize>>,
}

impl DeliveryPatch {
    pub(super) fn try_parse_token(
        &mut self,
        token: &str,
        opts: DeliveryParseOpts,
    ) -> Result<bool, String> {
        let Some((raw_key, op, val)) = split_key_op_val(token) else {
            return Ok(false);
        };
        let key = raw_key.to_ascii_lowercase();
        match key.as_str() {
            "single" => {
                if op != "=" {
                    return Err("single 参数请使用 single=photo,file".to_string());
                }
                if self.single.is_some() {
                    return Err("single= 参数不能重复指定".to_string());
                }
                if val == "-" {
                    if !opts.allow_clear {
                        return Err("仅 /edit 支持使用 single=- 恢复默认投递".to_string());
                    }
                    self.single = Some(PatchValue::Clear);
                } else {
                    self.single = Some(PatchValue::Set(parse_single_delivery(val)?));
                }
                Ok(true)
            }
            "multi" => {
                if !opts.allow_multi {
                    return Err("Booru 帖子仅支持单图，不支持 multi= 参数".to_string());
                }
                if op != "=" {
                    return Err("multi 参数请使用 multi=album,file,zip,tg".to_string());
                }
                if self.multi.is_some() {
                    return Err("multi= 参数不能重复指定".to_string());
                }
                if val == "-" {
                    if !opts.allow_clear {
                        return Err("仅 /edit 支持使用 multi=- 恢复默认投递".to_string());
                    }
                    self.multi = Some(PatchValue::Clear);
                } else {
                    let modes = parse_multi_delivery(val)?;
                    if modes.contains(&MultiDelivery::Telegraph) && !opts.has_telegraph {
                        return Err(
                            "Telegraph 未配置，无法使用 multi=tg（请先配置 [telegraph]）"
                                .to_string(),
                        );
                    }
                    self.multi = Some(PatchValue::Set(modes));
                }
                Ok(true)
            }
            "size" => {
                if !opts.allow_size {
                    return Err("仅 Pixiv 订阅支持 size= 参数".to_string());
                }
                if op != "=" {
                    return Err("size 参数请使用 size=orig|large|med|sq".to_string());
                }
                if self.image_size.is_some() {
                    return Err("size= 参数不能重复指定".to_string());
                }
                if val == "-" {
                    if !opts.allow_clear {
                        return Err("仅 /edit 支持使用 size=- 恢复默认清晰度".to_string());
                    }
                    self.image_size = Some(PatchValue::Clear);
                } else {
                    self.image_size = Some(PatchValue::Set(parse_image_size(val)?));
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn apply_to(&self, delivery: &mut DeliveryPreference) {
        if let Some(ref single) = self.single {
            delivery.single = match single {
                PatchValue::Set(modes) => Some(modes.clone()),
                PatchValue::Clear => None,
            };
        }
        if let Some(ref multi) = self.multi {
            delivery.multi = match multi {
                PatchValue::Set(modes) => Some(modes.clone()),
                PatchValue::Clear => None,
            };
            // Setting or resetting `multi` always clears legacy `add_telegraph`.
            delivery.add_telegraph = false;
        }
        if let Some(ref size) = self.image_size {
            delivery.image_size = match size {
                PatchValue::Set(size) => Some(*size),
                PatchValue::Clear => None,
            };
        }
    }

    pub(super) fn into_preference(self) -> DeliveryPreference {
        let mut delivery = DeliveryPreference::default();
        self.apply_to(&mut delivery);
        delivery
    }
}

fn parse_single_delivery(raw: &str) -> Result<Vec<SingleDelivery>, String> {
    if raw.is_empty() {
        return Err("single= 不能为空（可选：photo、file）".to_string());
    }
    let mut modes = Vec::new();
    for item in raw.split(',') {
        if item.is_empty() {
            return Err("single= 包含空项（可选：photo、file）".to_string());
        }
        let mode = match item.to_ascii_lowercase().as_str() {
            "photo" => SingleDelivery::Photo,
            "file" => SingleDelivery::File,
            _ => return Err(format!("不支持的 single 值：{item}（可选：photo、file）")),
        };
        modes.push(mode);
    }
    Ok(dedup_preserving_order(modes))
}

fn parse_multi_delivery(raw: &str) -> Result<Vec<MultiDelivery>, String> {
    if raw.is_empty() {
        return Err("multi= 不能为空（可选：album、file、zip、tg）".to_string());
    }
    let mut modes = Vec::new();
    for item in raw.split(',') {
        if item.is_empty() {
            return Err("multi= 包含空项（可选：album、file、zip、tg）".to_string());
        }
        let mode = match item.to_ascii_lowercase().as_str() {
            "album" => MultiDelivery::Album,
            "file" => MultiDelivery::File,
            "zip" => MultiDelivery::Zip,
            "tg" | "telegraph" => MultiDelivery::Telegraph,
            _ => {
                return Err(format!(
                    "不支持的 multi 值：{item}（可选：album、file、zip、tg）"
                ));
            }
        };
        modes.push(mode);
    }
    Ok(dedup_preserving_order(modes))
}

fn parse_image_size(raw: &str) -> Result<ImageSize, String> {
    match raw.to_ascii_lowercase().as_str() {
        "orig" | "original" => Ok(ImageSize::Original),
        "large" => Ok(ImageSize::Large),
        "med" | "medium" => Ok(ImageSize::Medium),
        "sq" | "square_medium" | "squaremedium" => Ok(ImageSize::SquareMedium),
        _ => Err(format!(
            "不支持的 size 值：{raw}（可选：orig、large、med、sq）"
        )),
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct TagFilterPatch {
    pub clear: bool,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

impl TagFilterPatch {
    pub(super) fn try_parse_token(
        &mut self,
        token: &str,
        allow_clear: bool,
    ) -> Result<bool, String> {
        if let Some((key, op, val)) = split_key_op_val(token) {
            if key.eq_ignore_ascii_case("tags") {
                if allow_clear && op == "=" && val == "-" {
                    if self.clear {
                        return Err("tags=- 参数重复".to_string());
                    }
                    if !self.include.is_empty() || !self.exclude.is_empty() {
                        return Err("tags=- 不能与 +tag / -tag 同时使用".to_string());
                    }
                    self.clear = true;
                    return Ok(true);
                }
                return Err(
                    "标签过滤请使用 +tag / -tag（在 /edit 中可使用 tags=- 清空）".to_string(),
                );
            }
        }
        if let Some(tag) = token.strip_prefix('+') {
            if tag.is_empty() {
                return Err("包含标签不能为空，请使用 +标签名".to_string());
            }
            if self.clear {
                return Err("tags=- 不能与 +tag / -tag 同时使用".to_string());
            }
            self.include.push(tag.to_string());
            return Ok(true);
        }
        if let Some(tag) = token.strip_prefix('-') {
            if tag.is_empty() {
                return Err("排除标签不能为空，请使用 -标签名".to_string());
            }
            if self.clear {
                return Err("tags=- 不能与 +tag / -tag 同时使用".to_string());
            }
            self.exclude.push(tag.to_string());
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn apply_to(&self, filter: &mut TagFilter) {
        if self.clear {
            *filter = TagFilter::default();
        } else if !self.include.is_empty() || !self.exclude.is_empty() {
            *filter = TagFilter::from_parts(self.include.clone(), self.exclude.clone());
        }
    }

    pub(super) fn into_filter(self) -> TagFilter {
        if self.clear || (self.include.is_empty() && self.exclude.is_empty()) {
            TagFilter::default()
        } else {
            TagFilter::from_parts(self.include, self.exclude)
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct PixivTagFilterPatch {
    pub min_views: Option<PatchValue<i64>>,
    pub min_bookmarks: Option<PatchValue<i64>>,
    pub min_bookmark_rate: Option<PatchValue<(f64, bool)>>,
    pub max_pages: Option<PatchValue<i64>>,
}

impl PixivTagFilterPatch {
    pub(super) fn try_parse_token(
        &mut self,
        token: &str,
        allow_clear: bool,
    ) -> Result<bool, String> {
        let Some((raw_key, op, val)) = split_key_op_val(token) else {
            return Ok(false);
        };
        let key = raw_key.to_ascii_lowercase();
        match key.as_str() {
            "v" | "views" => {
                if self.min_views.is_some() {
                    return Err("浏览量参数 v 重复".to_string());
                }
                if val == "-" && matches!(op, "=" | ">=") {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 v=- 清除浏览量过滤".to_string());
                    }
                    self.min_views = Some(PatchValue::Clear);
                } else {
                    let threshold = parse_positive_lower_bound_i64(op, val, "浏览量")?;
                    self.min_views = Some(PatchValue::Set(threshold));
                }
                Ok(true)
            }
            "b" | "bookmarks" => {
                if self.min_bookmarks.is_some() {
                    return Err("收藏量参数 b 重复".to_string());
                }
                if val == "-" && matches!(op, "=" | ">=") {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 b=- 清除收藏量过滤".to_string());
                    }
                    self.min_bookmarks = Some(PatchValue::Clear);
                } else {
                    let threshold = parse_positive_lower_bound_i64(op, val, "收藏量")?;
                    self.min_bookmarks = Some(PatchValue::Set(threshold));
                }
                Ok(true)
            }
            "r" | "rate" => {
                if self.min_bookmark_rate.is_some() {
                    return Err("收藏率参数 r 重复".to_string());
                }
                if val == "-" && matches!(op, "=" | ">=") {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 r=- 清除收藏率过滤".to_string());
                    }
                    self.min_bookmark_rate = Some(PatchValue::Clear);
                } else {
                    if !matches!(op, "=" | ">=" | ">") {
                        return Err("收藏率请使用 r=0.15、r>=0.15 或 r>0.15".to_string());
                    }
                    let rate: f64 = val
                        .parse()
                        .map_err(|_| "收藏率须为 0 到 1 之间的小数，例如 r=0.15".to_string())?;
                    if !rate.is_finite()
                        || !(0.0..=1.0).contains(&rate)
                        || (op == ">" && rate >= 1.0)
                    {
                        return Err("收藏率须为 0 到 1 之间的小数，例如 r=0.15".to_string());
                    }
                    self.min_bookmark_rate = Some(PatchValue::Set((rate, op == ">")));
                }
                Ok(true)
            }
            "p" | "pages" => {
                if self.max_pages.is_some() {
                    return Err("页数上限参数 p 重复".to_string());
                }
                if val == "-" && matches!(op, "=" | "<=") {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 p=- 清除页数上限".to_string());
                    }
                    self.max_pages = Some(PatchValue::Clear);
                } else {
                    let limit = match op {
                        "=" | "<=" => {
                            let n: i64 = val
                                .parse()
                                .map_err(|_| "页数上限须为正整数，例如 p=10".to_string())?;
                            if n <= 0 {
                                return Err("页数上限须为正整数".to_string());
                            }
                            n
                        }
                        "<" => {
                            let n: i64 = val
                                .parse()
                                .map_err(|_| "页数上限须为正整数，例如 p<10".to_string())?;
                            if n <= 1 {
                                return Err("页数上限须大于 1，例如 p<10".to_string());
                            }
                            n - 1
                        }
                        _ => {
                            return Err("Pixiv 标签页数上限请使用 p=N、p<=N 或 p<N".to_string());
                        }
                    };
                    self.max_pages = Some(PatchValue::Set(limit));
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn apply_to(&self, filter: &mut PixivTagFilter) {
        if let Some(ref v) = self.min_views {
            filter.min_views = match v {
                PatchValue::Set(n) => Some(*n),
                PatchValue::Clear => None,
            };
        }
        if let Some(ref b) = self.min_bookmarks {
            filter.min_bookmarks = match b {
                PatchValue::Set(n) => Some(*n),
                PatchValue::Clear => None,
            };
        }
        if let Some(ref r) = self.min_bookmark_rate {
            match r {
                PatchValue::Set((rate, strict)) => {
                    filter.min_bookmark_rate = Some(*rate);
                    filter.min_bookmark_rate_strict = *strict;
                }
                PatchValue::Clear => {
                    filter.min_bookmark_rate = None;
                    filter.min_bookmark_rate_strict = false;
                }
            }
        }
        if let Some(ref p) = self.max_pages {
            filter.max_pages = match p {
                PatchValue::Set(n) => Some(*n),
                PatchValue::Clear => None,
            };
        }
    }

    pub(super) fn into_initial_filter(self) -> Result<PixivTagFilter, &'static str> {
        let mut filter = PixivTagFilter::default();
        self.apply_to(&mut filter);
        if filter.min_views.is_none()
            && filter.min_bookmarks.is_none()
            && filter.min_bookmark_rate.is_none()
        {
            filter.min_views = Some(3000);
            filter.min_bookmark_rate = Some(0.15);
        }
        filter.validate()?;
        Ok(filter)
    }
}

fn parse_positive_lower_bound_i64(op: &str, val: &str, label: &str) -> Result<i64, String> {
    match op {
        "=" | ">=" => {
            let n: i64 = val.parse().map_err(|_| format!("{label}须为正整数"))?;
            if n <= 0 {
                return Err(format!("{label}须为正整数"));
            }
            Ok(n)
        }
        ">" => {
            let n: i64 = val.parse().map_err(|_| format!("{label}须为非负整数"))?;
            if n < 0 {
                return Err(format!("{label}须为非负整数"));
            }
            n.checked_add(1)
                .ok_or_else(|| format!("{label}数值超出范围"))
        }
        _ => Err(format!("{label}请使用 =、>= 或 > 比较符")),
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct BooruFilterPatch {
    pub score_min: Option<PatchValue<i32>>,
    pub fav_count_min: Option<PatchValue<i32>>,
    pub allowed_ratings: Option<PatchValue<Vec<BooruRating>>>,
    pub order: Option<OrderbyKind>,
}

impl BooruFilterPatch {
    pub(super) fn try_parse_token(
        &mut self,
        token: &str,
        allow_order: bool,
        allow_clear: bool,
    ) -> Result<bool, String> {
        let Some((raw_key, op, val)) = split_key_op_val(token) else {
            return Ok(false);
        };
        let key = raw_key.to_ascii_lowercase();
        match key.as_str() {
            "s" | "score" => {
                if self.score_min.is_some() {
                    return Err("分数参数 s 重复".to_string());
                }
                if val == "-" && matches!(op, "=" | ">=") {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 s=- 清除分数过滤".to_string());
                    }
                    self.score_min = Some(PatchValue::Clear);
                } else {
                    let threshold = parse_i32_lower_bound(op, val, "score")?;
                    self.score_min = Some(PatchValue::Set(threshold));
                }
                Ok(true)
            }
            "f" | "fav" => {
                if self.fav_count_min.is_some() {
                    return Err("收藏数参数 f 重复".to_string());
                }
                if val == "-" && matches!(op, "=" | ">=") {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 f=- 清除收藏过滤".to_string());
                    }
                    self.fav_count_min = Some(PatchValue::Clear);
                } else {
                    let threshold = parse_i32_lower_bound(op, val, "fav")?;
                    self.fav_count_min = Some(PatchValue::Set(threshold));
                }
                Ok(true)
            }
            "r" | "rating" => {
                if self.allowed_ratings.is_some() {
                    return Err("分级参数 r 重复".to_string());
                }
                if op != "=" {
                    return Err("分级筛选请使用 r=s,q,e".to_string());
                }
                if val == "-" {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 r=- 清除分级筛选".to_string());
                    }
                    self.allowed_ratings = Some(PatchValue::Clear);
                } else {
                    self.allowed_ratings = Some(PatchValue::Set(parse_booru_ratings(val)?));
                }
                Ok(true)
            }
            "o" | "order" => {
                if !allow_order {
                    return Err("仅 /bsub 支持 o= / order= 排序参数".to_string());
                }
                if op != "=" {
                    return Err("排序参数请使用 o=score|fav|rand".to_string());
                }
                if self.order.is_some() {
                    return Err("排序参数 o 重复".to_string());
                }
                let kind = match val.to_ascii_lowercase().as_str() {
                    "score" => OrderbyKind::Score,
                    "fav" | "favcount" => OrderbyKind::Fav,
                    "rand" | "random" => OrderbyKind::Random,
                    _ => {
                        return Err(format!("无效的 order 值：{val}（可选：score、fav、rand）"));
                    }
                };
                self.order = Some(kind);
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn apply_to(&self, filter: &mut BooruFilter) {
        if let Some(ref s) = self.score_min {
            filter.score_min = match s {
                PatchValue::Set(v) => Some(*v),
                PatchValue::Clear => None,
            };
        }
        if let Some(ref f) = self.fav_count_min {
            filter.fav_count_min = match f {
                PatchValue::Set(v) => Some(*v),
                PatchValue::Clear => None,
            };
        }
        if let Some(ref r) = self.allowed_ratings {
            filter.allowed_ratings = match r {
                PatchValue::Set(v) => v.clone(),
                PatchValue::Clear => Vec::new(),
            };
        }
    }
}

fn parse_i32_lower_bound(op: &str, val: &str, label: &str) -> Result<i32, String> {
    match op {
        "=" | ">=" => val
            .parse::<i32>()
            .map_err(|_| format!("{label} 参数无效：{val}，需要整数")),
        ">" => {
            let n = val
                .parse::<i32>()
                .map_err(|_| format!("{label} 参数无效：{val}，需要整数"))?;
            n.checked_add(1)
                .ok_or_else(|| format!("{label} 数值超出范围"))
        }
        _ => Err(format!("{label} 参数请使用 =、>= 或 >")),
    }
}

fn parse_booru_ratings(raw: &str) -> Result<Vec<BooruRating>, String> {
    if raw.is_empty() {
        return Err("rating 不能为空（可选：g、s、se、q、e）".to_string());
    }
    let mut ratings = Vec::new();
    for item in raw.split(',') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            return Err("rating 包含空项（可选：g、s、se、q、e）".to_string());
        }
        let rating = match trimmed.to_ascii_lowercase().as_str() {
            "g" | "general" => BooruRating::General,
            "s" | "safe" => BooruRating::Safe,
            "se" | "sensitive" => BooruRating::Sensitive,
            "q" | "questionable" => BooruRating::Questionable,
            "e" | "explicit" => BooruRating::Explicit,
            _ => {
                return Err(format!(
                    "无效的 rating 值：{trimmed}（可选：g/general、s/safe、se/sensitive、q/questionable、e/explicit）"
                ));
            }
        };
        if !ratings.contains(&rating) {
            ratings.push(rating);
        }
    }
    Ok(ratings)
}

#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct EhFilterPatch {
    pub min_rating: Option<PatchValue<(f64, bool)>>,
    pub min_pages: Option<PatchValue<u32>>,
    pub max_pages: Option<PatchValue<u32>>,
    pub categories: Option<PatchValue<u32>>,
}

impl EhFilterPatch {
    pub(super) fn try_parse_token(
        &mut self,
        token: &str,
        allow_clear: bool,
    ) -> Result<bool, String> {
        let Some((raw_key, op, val)) = split_key_op_val(token) else {
            return Ok(false);
        };
        let key = raw_key.to_ascii_lowercase();
        match key.as_str() {
            "r" | "rating" => {
                if self.min_rating.is_some() {
                    return Err("评分参数 r 重复".to_string());
                }
                if val == "-" && matches!(op, "=" | ">=") {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 r=- 清除评分过滤".to_string());
                    }
                    self.min_rating = Some(PatchValue::Clear);
                } else {
                    if !matches!(op, "=" | ">=" | ">") {
                        return Err("评分过滤请使用 r=4.5、r>=4.5 或 r>4.5".to_string());
                    }
                    let n: f64 = val
                        .parse()
                        .map_err(|_| format!("无效的评分值：{val}（范围 2.0-5.0）"))?;
                    if !n.is_finite() || !(2.0..=5.0).contains(&n) {
                        return Err(format!("评分范围须为 2.0 到 5.0，收到：{n}"));
                    }
                    self.min_rating = Some(PatchValue::Set((n, op == ">")));
                }
                Ok(true)
            }
            "p" | "pages" => {
                match op {
                    "=" if val == "-" => {
                        if !allow_clear {
                            return Err("仅 /edit 支持使用 p=- 清除页数过滤".to_string());
                        }
                        if self.min_pages.is_some() || self.max_pages.is_some() {
                            return Err("页数参数 p 重复".to_string());
                        }
                        self.min_pages = Some(PatchValue::Clear);
                        self.max_pages = Some(PatchValue::Clear);
                    }
                    "=" => {
                        return Err(
                            "E-Hentai 页数请使用 p>=N 或 p<=N（编辑清除可用 p=-）".to_string()
                        );
                    }
                    ">=" if val == "-" => {
                        if !allow_clear {
                            return Err("仅 /edit 支持使用 p>=- 清除最低页数".to_string());
                        }
                        if self.min_pages.is_some() {
                            return Err("最低页数参数 p>= 重复".to_string());
                        }
                        self.min_pages = Some(PatchValue::Clear);
                    }
                    "<=" if val == "-" => {
                        if !allow_clear {
                            return Err("仅 /edit 支持使用 p<=- 清除最高页数".to_string());
                        }
                        if self.max_pages.is_some() {
                            return Err("最高页数参数 p<= 重复".to_string());
                        }
                        self.max_pages = Some(PatchValue::Clear);
                    }
                    ">=" => {
                        if self.min_pages.is_some() {
                            return Err("最低页数参数 p>= 重复".to_string());
                        }
                        let n: u32 = val.parse().map_err(|_| format!("无效的页数值：{val}"))?;
                        self.min_pages = Some(PatchValue::Set(n));
                    }
                    ">" => {
                        if self.min_pages.is_some() {
                            return Err("最低页数参数 p> 重复".to_string());
                        }
                        let n: u32 = val.parse().map_err(|_| format!("无效的页数值：{val}"))?;
                        let min = n
                            .checked_add(1)
                            .ok_or_else(|| "页数值超出范围".to_string())?;
                        self.min_pages = Some(PatchValue::Set(min));
                    }
                    "<=" => {
                        if self.max_pages.is_some() {
                            return Err("最高页数参数 p<= 重复".to_string());
                        }
                        let n: u32 = val.parse().map_err(|_| format!("无效的页数值：{val}"))?;
                        if n == 0 {
                            return Err("最高页数须为正整数".to_string());
                        }
                        self.max_pages = Some(PatchValue::Set(n));
                    }
                    "<" => {
                        if self.max_pages.is_some() {
                            return Err("最高页数参数 p< 重复".to_string());
                        }
                        let n: u32 = val.parse().map_err(|_| format!("无效的页数值：{val}"))?;
                        if n <= 1 {
                            return Err("p< 的页数值须大于 1".to_string());
                        }
                        self.max_pages = Some(PatchValue::Set(n - 1));
                    }
                    _ => unreachable!("split_key_op_val only emits =, >=, <=, >, <"),
                }
                Ok(true)
            }
            "cat" => {
                if op != "=" {
                    return Err("分类筛选请使用 cat=doujinshi,manga".to_string());
                }
                if self.categories.is_some() {
                    return Err("分类参数 cat 重复".to_string());
                }
                if val == "-" {
                    if !allow_clear {
                        return Err("仅 /edit 支持使用 cat=- 清除分类筛选".to_string());
                    }
                    self.categories = Some(PatchValue::Clear);
                } else {
                    self.categories = Some(PatchValue::Set(parse_eh_category_bitmask(val)?));
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub(super) fn apply_to(
        &self,
        filter: &mut EhFilter,
        categories: &mut u32,
    ) -> Result<(), String> {
        if let Some(ref r) = self.min_rating {
            match r {
                PatchValue::Set((score, strict)) => {
                    filter.min_rating = Some(*score);
                    filter.min_rating_strict = *strict;
                }
                PatchValue::Clear => {
                    filter.min_rating = None;
                    filter.min_rating_strict = false;
                }
            }
        }
        if let Some(ref min_p) = self.min_pages {
            filter.min_pages = match min_p {
                PatchValue::Set(n) => Some(*n),
                PatchValue::Clear => None,
            };
        }
        if let Some(ref max_p) = self.max_pages {
            filter.max_pages = match max_p {
                PatchValue::Set(n) => Some(*n),
                PatchValue::Clear => None,
            };
        }
        if let Some(ref cat) = self.categories {
            *categories = match cat {
                PatchValue::Set(mask) => *mask,
                PatchValue::Clear => 0,
            };
        }
        if let (Some(min), Some(max)) = (filter.min_pages, filter.max_pages) {
            if min > max {
                return Err(format!("最低页数（{min}）不能大于最高页数（{max}）"));
            }
        }
        Ok(())
    }
}

pub(super) fn parse_eh_category_bitmask(raw: &str) -> Result<u32, String> {
    if raw.is_empty() {
        return Err("cat= 不能为空（例：cat=doujinshi,manga）".to_string());
    }
    let mut bitmask = 0u32;
    for part in raw.split(',') {
        let cat = part.trim();
        if cat.is_empty() {
            return Err("cat= 包含空项（例：cat=doujinshi,manga）".to_string());
        }
        if cat.eq_ignore_ascii_case("all") {
            continue;
        }
        let parsed =
            EhCategory::parse_str(cat).ok_or_else(|| format!("未知的 E-Hentai 分类：{cat}"))?;
        bitmask |= parsed as u32;
    }
    Ok(bitmask)
}
