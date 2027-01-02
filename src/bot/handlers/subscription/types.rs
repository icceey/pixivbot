use teloxide::types::ChatId;

/// Maximum number of subscriptions per page (also bounded by Telegram's 4096 UTF-16 limit).
pub(crate) const PAGE_SIZE: usize = 20;

/// Optional channel or Booru-site filter for `/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ListFilter {
    #[default]
    All,
    Pixiv,
    Booru,
    Ehentai,
    BooruSite(String),
}

impl ListFilter {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::All => "全部".to_string(),
            Self::Pixiv => "Pixiv".to_string(),
            Self::Booru => "Booru".to_string(),
            Self::Ehentai => "E-Hentai".to_string(),
            Self::BooruSite(site) => site.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListPaginationAction {
    Noop,
    Page {
        page: usize,
        target_chat_id: Option<ChatId>,
        is_channel: bool,
        filter: ListFilter,
    },
}

/// 批量操作结果收集器（HTML 渲染）
pub(crate) struct BatchResult {
    success: Vec<String>,
    failed: Vec<String>,
}

impl BatchResult {
    pub(crate) fn new() -> Self {
        Self {
            success: Vec::new(),
            failed: Vec::new(),
        }
    }

    pub(crate) fn add_success(&mut self, item: String) {
        self.success.push(item);
    }

    pub(crate) fn add_failure(&mut self, item: String) {
        self.failed.push(item);
    }

    pub(crate) fn has_success(&self) -> bool {
        !self.success.is_empty()
    }

    /// 构建成功/失败列表的响应消息，在成功列表后添加可选后缀
    pub(crate) fn build_response(
        &self,
        success_prefix: &str,
        failure_prefix: &str,
        success_suffix: Option<&str>,
    ) -> String {
        let mut response = String::new();

        if !self.success.is_empty() {
            response.push_str(success_prefix);
            response.push('\n');
            for item in &self.success {
                response.push_str(&format!("• {item}\n"));
            }
            if let Some(suffix) = success_suffix {
                response.push_str(suffix);
            }
        }

        if !self.failed.is_empty() {
            if !response.is_empty() {
                response.push('\n');
            }
            response.push_str(failure_prefix);
            response.push('\n');
            for item in &self.failed {
                response.push_str(&format!("• {item}\n"));
            }
        }

        response.trim_end().to_string()
    }
}
